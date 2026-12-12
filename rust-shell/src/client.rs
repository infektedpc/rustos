//! The Wayland client: one xdg_toplevel window on the
//! compositor's socket, driven by keyboard and pointer.
//!
//! Flow: connect to the compositor's socket, bind the globals
//! (`wl_compositor`, `wl_shm`, `wl_seat`, `xdg_wm_base`), open a
//! surface + toplevel, and on the first configure create one shm
//! pool + buffer and commit the launcher's pixels. Keys arrive
//! from the compositor's keyboard (focus follows the topmost
//! window, and the launcher is the only window): Up/Down move
//! the selection, Enter launches the selected service through
//! the supervisor, Esc quits. Pointer motion over a row moves
//! the selection there without launching; a left-button press
//! on a row selects and launches it, the same as Enter; the
//! pointer leaving the window clears the hover.
//!
//! The event loop waits on the Wayland socket with a 1 s poller
//! timeout, so the clock ticks even when no input arrives. The
//! shm buffer is a single memfd rewritten in place on every
//! redraw (the compositor releases the buffer after reading it,
//! so reuse is safe — the same pattern the compositor's own
//! test client uses).

use std::os::fd::{AsFd, OwnedFd};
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

use crate::launch::{apps_from_manifest, apps_from_status, SupervisorClient};
use crate::ui::{utc_clock_now, Launcher};

/// Internal key codes: XKB keycodes (evdev code + 8). The
/// `wl_keyboard` key field carries the raw evdev code by
/// protocol, so the dispatch handler adds 8 at the boundary
/// and everything past it speaks XKB, like a client feeding
/// xkbcommon. (Expecting evdev+8 on the wire paired with our
/// compositor sending it, and every key was dead on KWin,
/// which sends evdev.)
pub const KEY_UP: u32 = 111; // evdev KEY_UP 103
pub const KEY_DOWN: u32 = 116; // evdev KEY_DOWN 108
pub const KEY_ENTER: u32 = 36; // evdev KEY_ENTER 28
pub const KEY_ESC: u32 = 9; // evdev KEY_ESC 1

/// The evdev button code for the left mouse button — the
/// `wl_pointer` button field is the evdev code by protocol,
/// no offset, on every compositor.
pub const BTN_LEFT: u32 = 0x110;

/// The Wayland socket path when no flag overrides it — the same
/// default the compositor serves on.
pub fn default_socket_path() -> String {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => format!("{dir}/wayland-0"),
        _ => "/run/wayland-0".to_string(),
    }
}

/// Events the shell reports (the binary ignores them; the tests
/// assert on them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEvent {
    /// The window committed its first frame.
    Opened,
    /// The keyboard entered our surface.
    Entered,
    /// The keyboard left our surface.
    Left,
    /// The selection moved (new index).
    SelectionChanged(usize),
    /// Enter was pressed: the launch result.
    Launched {
        name: String,
        ok: bool,
        message: String,
    },
    /// The pointer left our surface; the hover is cleared.
    PointerLeft,
    /// Esc was pressed; the shell is quitting.
    Quit,
}

/// Options for one shell run.
pub struct ShellOptions {
    pub wayland_socket: String,
    pub supervisor_socket: String,
    pub manifest: Option<String>,
    pub width: i32,
    pub height: i32,
}

impl Default for ShellOptions {
    fn default() -> Self {
        ShellOptions {
            wayland_socket: default_socket_path(),
            supervisor_socket: rust_init::control::DEFAULT_SOCKET_PATH.to_string(),
            manifest: None,
            width: 640,
            height: 400,
        }
    }
}

struct ShellState {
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
    /// The shm pool fd (kept alive while the pool exists).
    pool_fd: Option<OwnedFd>,
    buffer: Option<wl_buffer::WlBuffer>,
    configured: bool,
    focused: bool,
    dirty: bool,
    quit: bool,
    launcher: Launcher,
    supervisor: SupervisorClient,
    report: Option<Sender<ShellEvent>>,
    window_size: (i32, i32),
}

impl ShellState {
    fn emit(&self, event: ShellEvent) {
        if let Some(tx) = &self.report {
            let _ = tx.send(event);
        }
    }

    /// Redraw the launcher into the shm buffer and commit it.
    /// No-op until the first configure (the buffer does not
    /// exist yet). A commit failure is logged by the caller —
    /// the shell keeps running on the next tick.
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
        let width = self.window_size.0;
        let height = self.window_size.1;
        let pixels = self.launcher.render(width, height);
        if self.buffer.is_none() {
            let size = (width * height * 4) as usize;
            let fd = match rustix::fs::memfd_create(
                "rust-shell-pool",
                rustix::fs::MemfdFlags::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) => {
                    eprintln!("[shell] cannot create shm pool: {e}");
                    return;
                }
            };
            if rustix::fs::ftruncate(&fd, size as u64).is_err() {
                eprintln!("[shell] cannot size shm pool");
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
                    eprintln!("[shell] short write to shm pool");
                    return;
                }
                Ok(n) => off += n,
                Err(e) => {
                    eprintln!("[shell] cannot write shm pool: {e}");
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
}

impl ShellState {
    fn new(
        launcher: Launcher,
        supervisor: SupervisorClient,
        report: Option<Sender<ShellEvent>>,
        window_size: (i32, i32),
    ) -> Self {
        ShellState {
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
            pool_fd: None,
            buffer: None,
            configured: false,
            focused: false,
            dirty: true,
            quit: false,
            launcher,
            supervisor,
            report,
            window_size,
        }
    }
}

// -- Wayland dispatch ----------------------------------------------

impl ShellState {
    /// Hover at surface-local point (`x`, `y`): when the point
    /// is over a row, move the selection there (without
    /// launching). No-op when the point is over no row or the
    /// row is already selected.
    fn hover_at(&mut self, x: f64, y: f64) {
        self.pointer_pos = Some((x, y));
        let (w, h) = self.window_size;
        let Some(row) = self.launcher.row_at(x as i32, y as i32, w, h) else {
            return;
        };
        if row != self.launcher.selected {
            self.launcher.selected = row;
            self.dirty = true;
            self.emit(ShellEvent::SelectionChanged(row));
        }
    }

    /// Launch the selected service through the supervisor — the
    /// shared body of Enter and pointer click. Reports the
    /// result in the status line and as a `Launched` event.
    fn launch_selected(&mut self) {
        let Some(name) = self.launcher.selected_name().map(str::to_owned) else {
            self.launcher.set_status("NOTHING TO LAUNCH");
            self.dirty = true;
            return;
        };
        match self.supervisor.start(&name) {
            Ok(()) => {
                self.launcher
                    .set_status(format!("STARTED {}", name.to_ascii_uppercase()));
                // Refresh the states so the row flips to RUNNING.
                if let Ok(services) = self.supervisor.status() {
                    let states: Vec<(String, crate::ui::AppState)> = apps_from_status(services)
                        .into_iter()
                        .map(|a| (a.name, a.state))
                        .collect();
                    self.launcher.set_states(&states);
                }
                self.emit(ShellEvent::Launched {
                    name: name.clone(),
                    ok: true,
                    message: String::new(),
                });
            }
            Err(message) => {
                self.launcher
                    .set_status(format!("FAILED: {}", message.to_ascii_uppercase()));
                self.emit(ShellEvent::Launched {
                    name,
                    ok: false,
                    message,
                });
            }
        }
        self.dirty = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ShellState {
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

impl Dispatch<wl_compositor::WlCompositor, ()> for ShellState {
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

impl Dispatch<wl_shm::WlShm, ()> for ShellState {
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

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ShellState {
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

impl Dispatch<wl_buffer::WlBuffer, ()> for ShellState {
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

impl Dispatch<wl_surface::WlSurface, ()> for ShellState {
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

impl Dispatch<wl_seat::WlSeat, ()> for ShellState {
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

impl Dispatch<wl_pointer::WlPointer, ()> for ShellState {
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
                state.emit(ShellEvent::PointerLeft);
            }
            wl_pointer::Event::Button {
                button,
                state: pressed,
                ..
            } => {
                // Left-button press on a row: select it (if it
                // is not already) and launch it, the same as
                // Enter. Other buttons and the release do
                // nothing.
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
                let Some(row) = state.launcher.row_at(x as i32, y as i32, w, h) else {
                    return;
                };
                if row != state.launcher.selected {
                    state.launcher.selected = row;
                    state.emit(ShellEvent::SelectionChanged(row));
                }
                state.launch_selected();
            }
            // Axis (wheel): the launcher has nothing scrollable,
            // so wheel events are ignored. Frame/axis-source/
            // axis-stop/axis-discrete carry no information the
            // shell needs.
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ShellState {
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
                state.emit(ShellEvent::Entered);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.focused = false;
                state.emit(ShellEvent::Left);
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
                        | wayland_client::WEnum::Value(wl_keyboard::KeyState::Repeated)
                );
                if !pressed {
                    return;
                }
                match key {
                    KEY_UP => {
                        state.launcher.move_up();
                        state.dirty = true;
                        state.emit(ShellEvent::SelectionChanged(state.launcher.selected));
                    }
                    KEY_DOWN => {
                        state.launcher.move_down();
                        state.dirty = true;
                        state.emit(ShellEvent::SelectionChanged(state.launcher.selected));
                    }
                    KEY_ENTER => {
                        state.launch_selected();
                    }
                    KEY_ESC => {
                        state.quit = true;
                        state.emit(ShellEvent::Quit);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for ShellState {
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

impl Dispatch<XdgSurface, ()> for ShellState {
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
                state.emit(ShellEvent::Opened);
            } else if state.dirty {
                state.redraw(qh);
            }
        }
    }
}

impl Dispatch<XdgToplevel, ()> for ShellState {
    fn event(
        _state: &mut Self,
        _proxy: &XdgToplevel,
        _event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// -- the run loop ----------------------------------------------------

/// Build the app list: supervisor status first (names + states),
/// the manifest file second (names only), empty + a status line
/// when neither answers.
fn load_apps(opts: &ShellOptions) -> (Vec<crate::ui::AppEntry>, String) {
    let supervisor = SupervisorClient::new(&opts.supervisor_socket);
    match supervisor.status() {
        Ok(services) => (apps_from_status(services), String::new()),
        Err(e) => {
            if let Some(path) = &opts.manifest {
                match apps_from_manifest(path) {
                    Ok(apps) => (
                        apps,
                        format!("SUPERVISOR UNREACHABLE: {}", e.to_ascii_uppercase()),
                    ),
                    Err(e2) => (vec![], format!("NO APPS: {}", e2.to_ascii_uppercase())),
                }
            } else {
                (
                    vec![],
                    format!("SUPERVISOR UNREACHABLE: {}", e.to_ascii_uppercase()),
                )
            }
        }
    }
}

/// Run the shell until Esc or a disconnect. `report` receives
/// the shell's events (the binary passes `None`).
///
/// The Wayland connect retries for up to 30 s: at boot the shell
/// starts after the compositor, but the compositor's socket
/// appears a moment after its process does, and the shell must
/// not die on that race. A socket that never appears is still a
/// clean error, never a hang.
pub fn run(opts: ShellOptions, report: Option<Sender<ShellEvent>>) -> Result<(), String> {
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

    let (apps, status) = load_apps(&opts);
    let mut launcher = Launcher::new(apps);
    launcher.set_clock(utc_clock_now());
    if !status.is_empty() {
        launcher.set_status(status);
    }
    let supervisor = SupervisorClient::new(&opts.supervisor_socket);
    let mut state = ShellState::new(launcher, supervisor, report, (opts.width, opts.height));

    // One pump: flush outgoing requests, try a non-blocking
    // read, dispatch what arrived. `dispatch_pending` alone
    // never touches the socket, so a loop that only calls it
    // would never send or receive anything.
    let pump = |queue: &mut wayland_client::EventQueue<ShellState>,
                state: &mut ShellState|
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
    toplevel.set_title("RustOS Launcher".to_string());
    toplevel.set_app_id("rust-shell".to_string());
    surface.commit();
    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel);

    // The main loop: wait on the Wayland socket with a 1 s
    // timeout so the clock ticks even with no input. The backend
    // handle is held for the loop: it owns the socket fd the
    // poller watches.
    let backend = conn.backend();
    let poller = Poller::new().map_err(|e| format!("cannot create poller: {e}"))?;
    use std::os::fd::AsRawFd;
    // SAFETY: the connection owns the fd and outlives the loop,
    // so the registration stays valid.
    unsafe { poller.add(backend.poll_fd().as_raw_fd(), Event::readable(0)) }
        .map_err(|e| format!("cannot poll Wayland socket: {e}"))?;
    let mut events = polling::Events::new();
    loop {
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        poller
            .wait(&mut events, Some(Duration::from_secs(1)))
            .map_err(|e| format!("poll failed: {e}"))?;
        // The poller is oneshot by default: re-arm the socket
        // after every wait, or the next key/enter would never
        // wake the loop (a timeout leaves it armed, but
        // re-arming unconditionally is harmless).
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
        // Clock tick: redraw when the second changed, or when a
        // key/launch marked the frame dirty.
        let now = utc_clock_now();
        if now != state.launcher.clock {
            state.launcher.set_clock(now);
            state.dirty = true;
        }
        if state.dirty {
            state.redraw(&qh);
            queue.flush().map_err(|e| format!("flush: {e}"))?;
        }
    }
}
