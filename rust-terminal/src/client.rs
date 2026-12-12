//! The Wayland client: one xdg_toplevel window on the
//! compositor's socket, running a shell in a pty.
//!
//! Flow: spawn the pty first (its size comes from the window
//! size, so a bad command fails before any Wayland work), then
//! connect to the compositor's socket, bind the globals
//! (`wl_compositor`, `wl_shm`, `wl_seat`, `xdg_wm_base`), open a
//! surface + toplevel, and on the first configure create one shm
//! pool + buffer and commit the terminal's pixels. Keys arrive
//! from the compositor's keyboard (focus follows the topmost
//! window): printable keys and control keys go to the pty master
//! (see [`crate::keys`]), arrow keys send their escape
//! sequences. Pty output is fed into the terminal model and
//! redrawn. `/` opens a scrollback search instead (see
//! [`crate::search`]): while it is open, keys go to the query,
//! Enter steps through the matches, and Esc cancels back to the
//! live bottom.
//!
//! The event loop waits on both the Wayland socket and the pty
//! master. When the child exits, the master hits EOF and the
//! terminal quits — the terminal's lifetime is the shell's
//! lifetime. The pointer is bound for wheel scrolling only:
//! the wheel scrolls the view through the scrollback (see
//! [`crate::term::Terminal::scroll_view_up`]), and there is no
//! mouse selection, so motion / button events are ignored.
//!
//! The shm buffer is a single memfd rewritten in place on every
//! redraw (the compositor releases the buffer after reading it,
//! so reuse is safe — the same pattern the launcher uses). A
//! resize drops the pool + buffer and recreates them at the new
//! size.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Sender;
use std::time::Duration;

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

use crate::keys::{
    key_to_bytes, scroll_key, Modifiers, ScrollKey, KEY_BACKSPACE, KEY_ENTER, KEY_ESC,
    KEY_PAGE_DOWN, KEY_PAGE_UP, KEY_SLASH,
};
use crate::pty::Pty;
use crate::render::{cols_for, render_search, rows_for};
use crate::search::Search;
use crate::term::Terminal;

/// The Wayland socket path when no flag overrides it — the same
/// default the compositor serves on.
pub fn default_socket_path() -> String {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => format!("{dir}/wayland-0"),
        _ => "/run/wayland-0".to_string(),
    }
}

/// Events the terminal reports (the binary ignores them; the
/// tests assert on them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// The window committed its first frame.
    Opened,
    /// The keyboard entered our surface.
    Entered,
    /// The keyboard left our surface.
    Left,
    /// The window was resized (new grid size, in cells).
    Resized { cols: usize, rows: usize },
    /// The child exited; the terminal is quitting.
    ChildExited,
}

/// Options for one terminal run.
pub struct TerminalOptions {
    pub wayland_socket: String,
    /// The program to run in the pty (`/bin/sh` by default).
    pub program: String,
    /// Arguments for the program.
    pub args: Vec<String>,
    pub width: i32,
    pub height: i32,
}

impl Default for TerminalOptions {
    fn default() -> Self {
        TerminalOptions {
            wayland_socket: default_socket_path(),
            program: "/bin/sh".to_string(),
            args: vec![],
            width: 640,
            height: 400,
        }
    }
}

pub struct TerminalState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    xdg_wm_base: Option<XdgWmBase>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<XdgSurface>,
    toplevel: Option<XdgToplevel>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// The pointer, bound for wheel scrolling only (no mouse
    /// selection in this slice).
    pointer: Option<wl_pointer::WlPointer>,
    /// Wheel input accumulated since the last `frame` event:
    /// the raw axis value (in scroll units, 10 per discrete
    /// step) and the discrete step count. `axis_discrete`
    /// wins over the raw value when both arrive — they
    /// describe the same gesture, and applying both would
    /// double-scroll.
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
    mods: Modifiers,
    term: Terminal,
    /// The open search, if the user is searching (`/`). While
    /// it is `Some`, keys go to the query, not the pty (see the
    /// keyboard handler); the renderer highlights its matches
    /// and draws its prompt on the last grid row.
    search: Option<Search>,
    pty: Pty,
    report: Option<Sender<TerminalEvent>>,
    window_size: (i32, i32),
}

impl TerminalState {
    pub fn new(
        pty: Pty,
        term: Terminal,
        report: Option<Sender<TerminalEvent>>,
        window_size: (i32, i32),
    ) -> Self {
        TerminalState {
            compositor: None,
            shm: None,
            seat: None,
            xdg_wm_base: None,
            surface: None,
            xdg_surface: None,
            toplevel: None,
            keyboard: None,
            pointer: None,
            wheel_value: 0.0,
            wheel_steps: 0,
            pool_fd: None,
            buffer: None,
            buffer_size: None,
            configured: false,
            focused: false,
            dirty: true,
            quit: false,
            mods: Modifiers::default(),
            term,
            search: None,
            pty,
            report,
            window_size,
        }
    }

    fn emit(&self, event: TerminalEvent) {
        if let Some(tx) = &self.report {
            let _ = tx.send(event);
        }
    }

    /// Apply a new window size: recompute the grid, resize the
    /// terminal model and the pty (SIGWINCH included), and drop
    /// the shm pool + buffer so the next redraw recreates them
    /// at the new size. A zero size is ignored (the compositor's
    /// initial configure is 0x0 — "client picks its size").
    /// Called by the toplevel Configure handler; also directly
    /// by the tests, which drive the same code path the handler
    /// does.
    pub fn resize_grid(&mut self, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        if (width, height) == self.window_size {
            return;
        }
        self.window_size = (width, height);
        let cols = cols_for(width);
        let rows = rows_for(height);
        self.term.resize(cols, rows);
        if let Err(e) = self.pty.set_winsize(cols as u16, rows as u16) {
            eprintln!("[terminal] cannot resize pty: {e}");
        }
        self.buffer = None;
        self.pool_fd = None;
        self.buffer_size = None;
        self.dirty = true;
        self.emit(TerminalEvent::Resized { cols, rows });
    }

    /// Read whatever the pty has, feed it to the terminal
    /// model, and mark the frame dirty. Returns `false` when
    /// the child is gone (EOF on the master) — the caller
    /// quits.
    fn drain_pty(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        loop {
            match self.pty.read(&mut buf) {
                Ok(0) => {
                    // EOF: the child exited.
                    self.pty.try_reap();
                    self.emit(TerminalEvent::ChildExited);
                    self.quit = true;
                    return false;
                }
                Ok(n) => {
                    self.term.feed(&buf[..n]);
                    // While searching, new output recomputes
                    // the matches against the live document —
                    // the highlight always tracks the ring —
                    // but the view is never moved here (the
                    // viewer's offset logic already keeps it
                    // on the same lines).
                    if let Some(search) = &mut self.search {
                        let lines = self.term.document_text();
                        search.refresh(&lines);
                    }
                    self.dirty = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return true;
                }
                Err(e) => {
                    eprintln!("[terminal] cannot read pty: {e}");
                    return true;
                }
            }
        }
    }

    /// Redraw the terminal into the shm buffer and commit it.
    /// No-op until the first configure (the buffer does not
    /// exist yet). A commit failure is logged by the caller —
    /// the terminal keeps running on the next tick.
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
        let pixels = render_search(&self.term, self.search.as_ref(), width, height);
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
                "rust-terminal-pool",
                rustix::fs::MemfdFlags::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) => {
                    eprintln!("[terminal] cannot create shm pool: {e}");
                    return;
                }
            };
            if rustix::fs::ftruncate(&fd, size as u64).is_err() {
                eprintln!("[terminal] cannot size shm pool");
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
        // same buffer: the compositor releases it after reading,
        // so reuse is safe.
        let mut off = 0usize;
        while off < pixels.len() {
            match rustix::io::pwrite(fd, &pixels[off..], off as u64) {
                Ok(0) => {
                    eprintln!("[terminal] short write to shm pool");
                    return;
                }
                Ok(n) => off += n,
                Err(e) => {
                    eprintln!("[terminal] cannot write shm pool: {e}");
                    return;
                }
            }
        }
        surface.attach(Some(buffer), 0, 0);
        // Damage the whole surface: compositors that honor
        // damage (KWin) repaint only damaged regions, so a
        // commit without damage changes nothing on screen —
        // typing and scrolling would look frozen. Our
        // compositor is strict about this too now.
        surface.damage(0, 0, width, height);
        surface.commit();
        self.dirty = false;
    }

    /// Apply the wheel input accumulated since the last
    /// `frame` event to the view. Discrete steps win over the
    /// raw axis value (they describe the same gesture).
    /// Positive is wheel-down, toward the live bottom; a wheel
    /// up from the live bottom enters scrollback mode. Three
    /// lines per step. A frame with no wheel input is a no-op.
    /// This compositor always sends `frame` (pointer version
    /// 5), so a pre-v5 pointer that sends axis events without
    /// frames would never scroll here — documented, not
    /// papered over.
    fn apply_wheel(&mut self) {
        let steps = if self.wheel_steps != 0 {
            let steps = std::mem::replace(&mut self.wheel_steps, 0);
            self.wheel_value = 0.0;
            steps
        } else {
            // One discrete step is 10 scroll units (the
            // libinput / weston convention); keep the
            // sub-step remainder for the next frame.
            let steps = (self.wheel_value / 10.0).round() as i32;
            self.wheel_value -= steps as f64 * 10.0;
            steps
        };
        if steps > 0 {
            self.term.scroll_view_down(3 * steps as usize);
        } else if steps < 0 {
            self.term.scroll_view_up(3 * (-steps) as usize);
        } else {
            return;
        }
        self.dirty = true;
    }
}

// -- Wayland dispatch ----------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for TerminalState {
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

impl Dispatch<wl_compositor::WlCompositor, ()> for TerminalState {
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

impl Dispatch<wl_shm::WlShm, ()> for TerminalState {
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

impl Dispatch<wl_shm_pool::WlShmPool, ()> for TerminalState {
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

impl Dispatch<wl_buffer::WlBuffer, ()> for TerminalState {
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

impl Dispatch<wl_surface::WlSurface, ()> for TerminalState {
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

impl Dispatch<wl_seat::WlSeat, ()> for TerminalState {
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
                // Wheel scrolling only: motion and buttons are
                // ignored (no mouse selection in this slice).
                let pointer = state.seat.as_ref().unwrap().get_pointer(qh, ());
                state.pointer = Some(pointer);
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for TerminalState {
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
                // Seed the modifier state from the keys held
                // down when focus arrived (the array is
                // little-endian u32 evdev codes; +8 converts
                // to the internal XKB codes, as in the key
                // handler below).
                let held: Vec<u32> = keys
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes(*c) + 8)
                    .collect();
                state.mods.seed(&held);
                state.emit(TerminalEvent::Entered);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.focused = false;
                state.emit(TerminalEvent::Left);
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                // Wire code is evdev; internal codes are XKB
                // (see keys.rs).
                let key = key + 8;
                let pressed = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed)
                        | wayland_client::WEnum::Value(wl_keyboard::KeyState::Repeated)
                );
                let released = matches!(
                    key_state,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Released)
                );
                if released {
                    // Modifier release updates the tracked
                    // state; nothing goes to the pty.
                    state.mods.update(key, false);
                    return;
                }
                if !pressed {
                    return;
                }
                // A modifier press updates the tracked state
                // and produces no bytes.
                if state.mods.update(key, true) {
                    return;
                }
                // Search mode: keys go to the query, not the
                // pty. `/` opened it (below); while it is
                // open:
                // - Esc cancels the search and returns to the
                //   live bottom. A second `/` is just a query
                //   character — one cancel key, no second one
                //   to remember.
                // - Enter steps to the next match (downward,
                //   wrapping) and jumps the view to it.
                // - Backspace edits the query.
                // - PageUp / PageDown (plain or shifted) scroll
                //   the view one screenful and stay in search
                //   — paging through matches is part of
                //   searching, so the pty never sees them here.
                // - A printable key appends to the query.
                // - Anything else that would send bytes to the
                //   pty (arrows, Tab, Ctrl combinations, ...)
                //   exits the search AND scrollback first — the
                //   viewer's exit rule — and the bytes still go
                //   to the pty as usual.
                // The wheel scrolls the view without exiting
                // the search either (see `apply_wheel`).
                if state.search.is_some() {
                    if key == KEY_ESC {
                        state.search = None;
                        state.term.scroll_to_bottom();
                        state.dirty = true;
                        return;
                    }
                    if key == KEY_ENTER {
                        if let Some(search) = &mut state.search {
                            search.next();
                            if let Some(m) = search.current_match() {
                                state.term.show_line(m.line);
                            }
                        }
                        state.dirty = true;
                        return;
                    }
                    if key == KEY_BACKSPACE {
                        let lines = state.term.document_text();
                        if let Some(search) = &mut state.search {
                            search.pop_char(&lines);
                            if let Some(m) = search.current_match() {
                                state.term.show_line(m.line);
                            }
                        }
                        state.dirty = true;
                        return;
                    }
                    if key == KEY_PAGE_UP || key == KEY_PAGE_DOWN {
                        let rows = state.term.rows;
                        if key == KEY_PAGE_UP {
                            state.term.scroll_view_up(rows);
                        } else {
                            state.term.scroll_view_down(rows);
                        }
                        state.dirty = true;
                        return;
                    }
                    if let Some(bytes) = key_to_bytes(key, &state.mods) {
                        // A single printable character (possibly
                        // multi-byte UTF-8) appends to the
                        // query; a control byte is not a query
                        // character and falls through to the
                        // exit-and-send path below.
                        if let Ok(s) = std::str::from_utf8(&bytes) {
                            if let Some(c) = s
                                .chars()
                                .next()
                                .filter(|c| s.chars().count() == 1 && !c.is_control())
                            {
                                let lines = state.term.document_text();
                                if let Some(search) = &mut state.search {
                                    search.push_char(c, &lines);
                                    if let Some(m) = search.current_match() {
                                        state.term.show_line(m.line);
                                    }
                                }
                                state.dirty = true;
                                return;
                            }
                        }
                        // Not a query character: exit the search
                        // and scrollback, then send the bytes.
                        state.search = None;
                        state.term.scroll_to_bottom();
                        if let Err(e) = state.pty.write(&bytes) {
                            eprintln!("[terminal] cannot write pty: {e}");
                        }
                        return;
                    }
                    // Modifier-only / unknown keys in search
                    // mode: nothing.
                    return;
                }
                // `/` (no modifiers) opens a search from the
                // current view position; the query starts
                // empty and nothing goes to the pty.
                if key == KEY_SLASH && !state.mods.shift && !state.mods.ctrl && !state.mods.alt {
                    let anchor = state.term.view_top_line();
                    state.search = Some(Search::new(anchor));
                    state.dirty = true;
                    return;
                }
                // Shift+PageUp / Shift+PageDown scroll the
                // view through the scrollback; they never
                // reach the pty. One screenful per press.
                if let Some(scroll) = scroll_key(key, &state.mods) {
                    match scroll {
                        ScrollKey::Up => {
                            let rows = state.term.rows;
                            state.term.scroll_view_up(rows);
                        }
                        ScrollKey::Down => {
                            let rows = state.term.rows;
                            state.term.scroll_view_down(rows);
                        }
                    }
                    state.dirty = true;
                    return;
                }
                if let Some(bytes) = key_to_bytes(key, &state.mods) {
                    // Any key that types exits scrollback mode
                    // first, back to the live bottom — the
                    // bytes still go to the pty as usual.
                    if state.term.in_scrollback() {
                        state.term.scroll_to_bottom();
                    }
                    if let Err(e) = state.pty.write(&bytes) {
                        eprintln!("[terminal] cannot write pty: {e}");
                    }
                }
            }
            // No `modifiers` event handling: this compositor
            // never sends one (see wayland.rs — it forwards
            // raw key events only), so the modifiers are
            // tracked from the modifier keys themselves.
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for TerminalState {
    fn event(
        state: &mut Self,
        _proxy: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            // Wheel: accumulate, apply on `frame` (see
            // `apply_wheel`). Horizontal scroll has no meaning
            // in a terminal and is ignored.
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
            // Enter / leave / motion / button: no mouse
            // selection in this slice, so nothing to do.
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for TerminalState {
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

impl Dispatch<XdgSurface, ()> for TerminalState {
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
                state.emit(TerminalEvent::Opened);
            } else if state.dirty {
                state.redraw(qh);
            }
        }
    }
}

impl Dispatch<XdgToplevel, ()> for TerminalState {
    fn event(
        state: &mut Self,
        _proxy: &XdgToplevel,
        event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            // A nonzero configure resizes the grid and the pty;
            // 0x0 is the initial "client picks its size".
            let before = state.window_size;
            state.resize_grid(width, height);
            if state.window_size != before && state.configured {
                state.redraw(qh);
            }
        }
    }
}

// -- the run loop ----------------------------------------------------

/// Run the terminal until the child exits or a disconnect.
/// `report` receives the terminal's events (the binary passes
/// `None`).
///
/// The Wayland connect retries for up to 30 s: at boot the
/// terminal starts after the compositor, but the compositor's
/// socket appears a moment after its process does, and the
/// terminal must not die on that race. A socket that never
/// appears is still a clean error, never a hang.
pub fn run(opts: TerminalOptions, report: Option<Sender<TerminalEvent>>) -> Result<(), String> {
    // Spawn the pty first: its size comes from the window size,
    // and a bad command fails fast, before any Wayland work.
    let cols = cols_for(opts.width) as u16;
    let rows = rows_for(opts.height) as u16;
    let pty = Pty::spawn(&opts.program, &opts.args, cols, rows)
        .map_err(|e| format!("cannot spawn {}: {e}", opts.program))?;
    let term = Terminal::new(cols as usize, rows as usize);

    let stream = {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match UnixStream::connect(&opts.wayland_socket) {
                Ok(s) => break s,
                Err(e) => {
                    if std::time::Instant::now() > deadline {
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

    let mut state = TerminalState::new(pty, term, report, (opts.width, opts.height));

    // One pump: flush outgoing requests, try a non-blocking
    // read, dispatch what arrived. `dispatch_pending` alone
    // never touches the socket, so a loop that only calls it
    // would never send or receive anything.
    let pump = |queue: &mut wayland_client::EventQueue<TerminalState>,
                state: &mut TerminalState|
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
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        pump(&mut queue, &mut state)?;
        if state.compositor.is_some()
            && state.shm.is_some()
            && state.seat.is_some()
            && state.xdg_wm_base.is_some()
        {
            break;
        }
        if std::time::Instant::now() > deadline {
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
    toplevel.set_title("RustOS Terminal".to_string());
    toplevel.set_app_id("rust-terminal".to_string());
    surface.commit();
    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel);

    // The main loop waits on both the Wayland socket and the
    // pty master. No periodic work: the cursor does not blink
    // and there is no clock, so the wait has no timeout.
    let backend = conn.backend();
    let poller = Poller::new().map_err(|e| format!("cannot create poller: {e}"))?;
    // SAFETY: the connection owns the Wayland fd and the state
    // owns the pty master fd, and both outlive the loop, so the
    // registrations stay valid.
    unsafe { poller.add(backend.poll_fd().as_raw_fd(), Event::readable(0)) }
        .map_err(|e| format!("cannot poll Wayland socket: {e}"))?;
    unsafe { poller.add(state.pty.as_fd().as_raw_fd(), Event::readable(1)) }
        .map_err(|e| format!("cannot poll pty master: {e}"))?;
    let mut events = polling::Events::new();
    loop {
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        poller
            .wait(&mut events, None)
            .map_err(|e| format!("poll failed: {e}"))?;
        // The poller is oneshot by default: re-arm both fds
        // after every wait, or the next event would never wake
        // the loop.
        let _ = poller.modify(backend.poll_fd(), Event::readable(0));
        let _ = poller.modify(state.pty.as_fd(), Event::readable(1));
        let mut wayland_ready = false;
        let mut pty_ready = false;
        for ev in events.iter() {
            if ev.key == 0 {
                wayland_ready = true;
            } else if ev.key == 1 {
                pty_ready = true;
            }
        }
        events.clear();
        if wayland_ready {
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
            queue
                .dispatch_pending(&mut state)
                .map_err(|e| format!("dispatch: {e}"))?;
        }
        if pty_ready {
            // A false return means the child exited.
            if !state.drain_pty() {
                return Ok(());
            }
        }
        if state.quit {
            return Ok(());
        }
        if state.dirty {
            state.redraw(&qh);
            queue.flush().map_err(|e| format!("flush: {e}"))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Read from the pty until `needle` appears or the timeout
    /// hits. Returns everything read so far.
    fn read_until(pty: &Pty, needle: &[u8], timeout: Duration) -> Vec<u8> {
        let mut out = Vec::new();
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 1024];
        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.windows(needle.len()).any(|w| w == needle) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
        out
    }

    /// `resize_grid` — the exact code the toplevel Configure
    /// handler calls — resizes the pty the child sees. The
    /// window starts at 640x400 (53x28); resizing to 1200x700
    /// gives 100x50, and `stty size` in the child reports it.
    #[test]
    fn resize_grid_resizes_the_pty() {
        let pty = Pty::spawn("/bin/sh", &[], 53, 28).unwrap();
        let term = Terminal::new(53, 28);
        let (tx, rx) = std::sync::mpsc::channel::<TerminalEvent>();
        let mut state = TerminalState::new(pty, term, Some(tx), (640, 400));
        // The initial size is visible first.
        state.pty.write(b"stty size\n").unwrap();
        let out = read_until(&state.pty, b"28 53", Duration::from_secs(5));
        assert!(
            out.windows(5).any(|w| w == b"28 53"),
            "initial stty did not report 28 53: {out:?}"
        );
        state.resize_grid(1200, 700);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(TerminalEvent::Resized {
                cols: 100,
                rows: 50
            })
        );
        state.pty.write(b"stty size\n").unwrap();
        let out = read_until(&state.pty, b"50 100", Duration::from_secs(5));
        assert!(
            out.windows(6).any(|w| w == b"50 100"),
            "stty did not report 50 100 after resize: {out:?}"
        );
        // A 0x0 configure (the compositor's initial one) is a
        // no-op, and so is resizing to the current size.
        state.resize_grid(0, 0);
        state.resize_grid(1200, 700);
        assert!(rx.try_recv().is_err(), "spurious Resized event");
        state.pty.write(b"exit\n").unwrap();
    }
}
