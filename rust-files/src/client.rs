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
//! Home/End jump to the first/last entry, PageUp/PageDown move
//! by a screenful, `.` toggles hidden files, Esc quits.
//! Pointer: hover over a row selects it, a left click selects,
//! a double-click (two presses on the same row within 400 ms)
//! opens it, the wheel scrolls the list 3 rows per step
//! without moving the selection, and leaving the window clears
//! the hover.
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

use crate::model::{Browser, OpenOutcome};
use crate::ui::{render, row_at, visible_rows};

/// Wayland key codes (evdev code + 8 — the compositor sends
/// the XKB keycode, which is the evdev code offset by 8).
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

/// The evdev button code for the left mouse button (the
/// compositor sends Wayland button codes as evdev codes).
pub const BTN_LEFT: u32 = 0x110;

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
        let pixels = render(&self.browser, width, height);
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
        surface.commit();
        self.dirty = false;
    }

    /// Hover at surface-local point (`x`, `y`): when the point
    /// is over a row, move the selection there (without
    /// opening). No-op when the point is over no row or the row
    /// is already selected.
    fn hover_at(&mut self, x: f64, y: f64) {
        self.pointer_pos = Some((x, y));
        let (w, h) = self.window_size;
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
            }
            None => {
                self.emit(FilesEvent::StatusChanged(self.browser.status.clone()));
            }
        }
        self.dirty = true;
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
        if let wl_seat::Event::Capabilities {
            capabilities: wayland_client::WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) {
                let keyboard = state.seat.as_ref().unwrap().get_keyboard(qh, ());
                state.keyboard = Some(keyboard);
            }
            if caps.contains(wl_seat::Capability::Pointer) {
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
                state.hover_at(surface_x, surface_y);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.hover_at(surface_x, surface_y);
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_pos = None;
                state.emit(FilesEvent::PointerLeft);
            }
            wl_pointer::Event::Button {
                button,
                state: pressed,
                ..
            } => {
                // Left-button press on a row: select it. A
                // second press on the same row within
                // DOUBLE_CLICK opens it, the same as Enter.
                // Other buttons and the release do nothing.
                let is_press = matches!(
                    pressed,
                    wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed)
                );
                if !is_press || button != BTN_LEFT {
                    return;
                }
                let Some((x, y)) = state.pointer_pos else {
                    return;
                };
                let (w, h) = state.window_size;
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
            wl_keyboard::Event::Enter { .. } => {
                state.focused = true;
                state.emit(FilesEvent::Entered);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.focused = false;
                state.emit(FilesEvent::Left);
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                let pressed = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed)
                );
                let repeated = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Repeated)
                );
                if !pressed && !repeated {
                    return;
                }
                // Movement keys repeat on hold (the compositor
                // sends Repeated); action keys (Enter, Esc, `.`,
                // Home, End) fire once per press, so holding
                // Enter cannot tunnel through directories.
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
                    KEY_ENTER | KEY_RIGHT if pressed => {
                        state.open_selected();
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
