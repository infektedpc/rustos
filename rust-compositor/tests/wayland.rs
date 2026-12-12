//! Wayland integration tests: a real Wayland client (the
//! `wayland-client` crate) against the compositor's socket.
//!
//! The client runs on its own thread; the test thread drives the
//! compositor with `step()` and watches the mock backend's
//! recorded frames. The client and the compositor talk over a
//! real Unix socket in `/tmp`, so this proves the wire protocol,
//! not just the in-process state.

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use rust_compositor::{Compositor, MockBackend};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{
    xdg_surface, xdg_surface::XdgSurface, xdg_toplevel, xdg_toplevel::XdgToplevel, xdg_wm_base,
    xdg_wm_base::XdgWmBase,
};

// -- the test client -----------------------------------------------

/// Commands the test thread sends the client thread.
enum ClientCmd {
    Open {
        title: String,
        width: i32,
        height: i32,
        /// ARGB bytes (B,G,R,A per pixel), width * height * 4.
        pixels: Vec<u8>,
    },
    /// A buffer with an unsupported format (the server must kill
    /// the client with a protocol error).
    OpenBadFormat {
        width: i32,
        height: i32,
    },
    Disconnect,
}

/// Events the client thread reports back.
#[derive(Debug, PartialEq)]
enum ClientEvent {
    Ready,
    Committed { title: String },
    FrameDone,
    Entered,
    Left,
    Key { code: u32, state: u32 },
    PointerEntered { x: f64, y: f64 },
    PointerLeft,
    PointerMotion { x: f64, y: f64 },
    PointerButton { button: u32, state: u32 },
    PointerAxis { vertical: bool, value: f64 },
    Error(String),
}

struct ClientState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    xdg_wm_base: Option<XdgWmBase>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<XdgSurface>,
    toplevel: Option<XdgToplevel>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    /// The pool fd is kept alive while the pool exists.
    pool_fd: Option<OwnedFd>,
    /// A window waiting for its first configure.
    pending_open: Option<(String, i32, i32, Vec<u8>)>,
    ev_tx: Sender<ClientEvent>,
}

impl ClientState {
    fn open_window(
        &mut self,
        qh: &QueueHandle<Self>,
        title: String,
        width: i32,
        height: i32,
        pixels: Vec<u8>,
    ) {
        let compositor = self.compositor.as_ref().unwrap();
        let surface = compositor.create_surface(qh, ());
        let xdg_surface = self
            .xdg_wm_base
            .as_ref()
            .unwrap()
            .get_xdg_surface(&surface, qh, ());
        let toplevel = xdg_surface.get_toplevel(qh, ());
        toplevel.set_title(title.clone());
        // xdg-shell initial commit (no buffer): the compositor
        // sends the first configure only after this, like KWin.
        surface.commit();
        self.surface = Some(surface);
        self.xdg_surface = Some(xdg_surface);
        self.toplevel = Some(toplevel);
        self.pending_open = Some((title, width, height, pixels));
        // The configure arrives via the event loop; the
        // xdg_surface handler acks it and attaches the buffer.
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClientState {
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

impl Dispatch<wl_compositor::WlCompositor, ()> for ClientState {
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

impl Dispatch<wl_shm::WlShm, ()> for ClientState {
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

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ClientState {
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

impl Dispatch<wl_buffer::WlBuffer, ()> for ClientState {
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

impl Dispatch<wl_surface::WlSurface, ()> for ClientState {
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

impl Dispatch<wl_callback::WlCallback, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &wl_callback::WlCallback,
        _event: wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let _ = state.ev_tx.send(ClientEvent::FrameDone);
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ClientState {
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

impl Dispatch<wl_pointer::WlPointer, ()> for ClientState {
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
                let _ = state.ev_tx.send(ClientEvent::PointerEntered {
                    x: surface_x,
                    y: surface_y,
                });
            }
            wl_pointer::Event::Leave { .. } => {
                let _ = state.ev_tx.send(ClientEvent::PointerLeft);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let _ = state.ev_tx.send(ClientEvent::PointerMotion {
                    x: surface_x,
                    y: surface_y,
                });
            }
            wl_pointer::Event::Button {
                button,
                state: pressed,
                ..
            } => {
                let state_num = match pressed {
                    wayland_client::WEnum::Value(wl_pointer::ButtonState::Released) => 0,
                    wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed) => 1,
                    _ => 99,
                };
                let _ = state.ev_tx.send(ClientEvent::PointerButton {
                    button,
                    state: state_num,
                });
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                let vertical = matches!(
                    axis,
                    wayland_client::WEnum::Value(wl_pointer::Axis::VerticalScroll)
                );
                let _ = state
                    .ev_tx
                    .send(ClientEvent::PointerAxis { vertical, value });
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ClientState {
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
                let _ = state.ev_tx.send(ClientEvent::Entered);
            }
            wl_keyboard::Event::Leave { .. } => {
                let _ = state.ev_tx.send(ClientEvent::Left);
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                let state_num = match key_state {
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Released) => 0,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed) => 1,
                    wayland_client::WEnum::Value(wl_keyboard::KeyState::Repeated) => 2,
                    _ => 99,
                };
                let _ = state.ev_tx.send(ClientEvent::Key {
                    code: key,
                    state: state_num,
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &XdgWmBase,
        _event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgSurface, ()> for ClientState {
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
            if let Some((title, width, height, pixels)) = state.pending_open.take() {
                // Build the shm pool + buffer, attach, commit.
                let size = (width * height * 4) as usize;
                let fd =
                    rustix::fs::memfd_create("test-pool", rustix::fs::MemfdFlags::empty()).unwrap();
                rustix::fs::ftruncate(&fd, size as u64).unwrap();
                let mut written = 0;
                while written < pixels.len() {
                    written += rustix::io::write(&fd, &pixels[written..]).unwrap();
                }
                let pool = state
                    .shm
                    .as_ref()
                    .unwrap()
                    .create_pool(fd.as_fd(), size as i32, qh, ());
                let buffer = pool.create_buffer(
                    0,
                    width,
                    height,
                    width * 4,
                    wl_shm::Format::Argb8888,
                    qh,
                    (),
                );
                state.pool_fd = Some(fd);
                let surface = state.surface.as_ref().unwrap();
                surface.attach(Some(&buffer), 0, 0);
                surface.damage(0, 0, width, height);
                surface.frame(qh, ());
                surface.commit();
                let _ = state.ev_tx.send(ClientEvent::Committed { title });
            }
        }
    }
}

impl Dispatch<XdgToplevel, ()> for ClientState {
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

/// Spawn a client thread connected to `socket_path`. Returns the
/// command sender and the event receiver.
fn spawn_client(socket_path: &str) -> (Sender<ClientCmd>, Receiver<ClientEvent>) {
    let (cmd_tx, cmd_rx) = channel::<ClientCmd>();
    let (ev_tx, ev_rx) = channel::<ClientEvent>();
    let socket_path = socket_path.to_string();
    std::thread::spawn(move || {
        let stream = match UnixStream::connect(&socket_path) {
            Ok(s) => s,
            Err(e) => {
                let _ = ev_tx.send(ClientEvent::Error(format!("connect: {e}")));
                return;
            }
        };
        let conn = match Connection::from_socket(stream) {
            Ok(c) => c,
            Err(e) => {
                let _ = ev_tx.send(ClientEvent::Error(format!("wayland connect: {e}")));
                return;
            }
        };
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let display = conn.display();
        display.get_registry(&qh, ());
        let mut state = ClientState {
            compositor: None,
            shm: None,
            seat: None,
            xdg_wm_base: None,
            surface: None,
            xdg_surface: None,
            toplevel: None,
            keyboard: None,
            pointer: None,
            pool_fd: None,
            pending_open: None,
            ev_tx: ev_tx.clone(),
        };
        // Wait for the globals (bounded: the compositor is
        // stepped by the test thread, so they arrive).
        // One pump: flush outgoing requests, try a non-blocking
        // read, dispatch what arrived. `dispatch_pending` alone
        // never touches the socket, so a loop that only calls it
        // would never send or receive anything.
        let pump = |queue: &mut wayland_client::EventQueue<ClientState>,
                    state: &mut ClientState|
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
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Err(e) = pump(&mut queue, &mut state) {
                let _ = ev_tx.send(ClientEvent::Error(e));
                return;
            }
            if state.compositor.is_some()
                && state.shm.is_some()
                && state.seat.is_some()
                && state.xdg_wm_base.is_some()
            {
                break;
            }
            if Instant::now() > deadline {
                let _ = ev_tx.send(ClientEvent::Error("globals never arrived".to_string()));
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = ev_tx.send(ClientEvent::Ready);
        loop {
            if let Err(e) = pump(&mut queue, &mut state) {
                let _ = ev_tx.send(ClientEvent::Error(e));
                return;
            }
            match cmd_rx.try_recv() {
                Ok(ClientCmd::Open {
                    title,
                    width,
                    height,
                    pixels,
                }) => {
                    state.open_window(&qh, title, width, height, pixels);
                }
                Ok(ClientCmd::OpenBadFormat { width, height }) => {
                    // A buffer in an unsupported format: the
                    // server posts wl_shm.error and kills us.
                    let size = (width * height * 4) as usize;
                    let fd = rustix::fs::memfd_create("test-pool", rustix::fs::MemfdFlags::empty())
                        .unwrap();
                    rustix::fs::ftruncate(&fd, size as u64).unwrap();
                    let pool =
                        state
                            .shm
                            .as_ref()
                            .unwrap()
                            .create_pool(fd.as_fd(), size as i32, &qh, ());
                    let _buffer = pool.create_buffer(
                        0,
                        width,
                        height,
                        width * 4,
                        wl_shm::Format::Rgb565,
                        &qh,
                        (),
                    );
                    state.pool_fd = Some(fd);
                    // Flush so the request reaches the server.
                    let _ = queue.flush();
                }
                Ok(ClientCmd::Disconnect) => {
                    // Dropping the connection ends the client;
                    // the server must drop its window.
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    (cmd_tx, ev_rx)
}

// -- test helpers --------------------------------------------------

/// Step the compositor until `cond` holds or the timeout hits.
/// Returns whether the condition held.
fn step_until(
    comp: &mut Compositor<MockBackend>,
    timeout: Duration,
    cond: impl Fn(&Compositor<MockBackend>) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        comp.step();
        if cond(comp) {
            return true;
        }
        if Instant::now() > deadline {
            return cond(comp);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Wait for a client event matching `pred`, stepping the
/// compositor meanwhile. Returns the matching event.
fn wait_event(
    comp: &mut Compositor<MockBackend>,
    rx: &Receiver<ClientEvent>,
    timeout: Duration,
    pred: impl Fn(&ClientEvent) -> bool,
) -> Option<ClientEvent> {
    let deadline = Instant::now() + timeout;
    loop {
        comp.step();
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(ev) => {
                // If the caller is waiting for this event (test 3
                // waits for the expected protocol error), hand it
                // over; any other client error fails the test right
                // away with the reason attached, instead of timing
                // out mysteriously below.
                if pred(&ev) {
                    return Some(ev);
                }
                if let ClientEvent::Error(msg) = &ev {
                    panic!("client error: {msg}");
                }
                // Some other event arrived first; keep waiting
                // (keys/enter may precede the one we want).
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
        if Instant::now() > deadline {
            return None;
        }
    }
}

fn px_at(px: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y as usize) * (width as usize) + (x as usize)) * 4;
    [px[i], px[i + 1], px[i + 2], px[i + 3]]
}

/// The last presented frame's pixels, or None when nothing was
/// presented yet.
fn last_frame_pixels(comp: &Compositor<MockBackend>) -> Option<Vec<u8>> {
    comp.backend()
        .presented
        .last()
        .map(|f| f.rasterize(1024, 768))
}

/// A solid ARGB window: every pixel B,G,R,A.
fn solid_argb(width: i32, height: i32, b: u8, g: u8, r: u8) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        pixels.extend_from_slice(&[b, g, r, 0xFF]);
    }
    pixels
}

fn key_bytes(code: u16, value: i32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[16..18].copy_from_slice(&1u16.to_ne_bytes()); // EV_KEY
    b[18..20].copy_from_slice(&code.to_ne_bytes());
    b[20..24].copy_from_slice(&value.to_ne_bytes());
    b
}

/// Any evdev event: `ty` 2 = EV_REL, 3 = EV_ABS.
fn event_bytes(ty: u16, code: u16, value: i32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[16..18].copy_from_slice(&ty.to_ne_bytes());
    b[18..20].copy_from_slice(&code.to_ne_bytes());
    b[20..24].copy_from_slice(&value.to_ne_bytes());
    b
}

fn make_compositor(socket_path: &str) -> (Compositor<MockBackend>, OwnedFd) {
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    let mut comp = Compositor::new(
        MockBackend::new(1024, 768),
        None,
        Some(reader),
        None,
        Some(socket_path.to_string()),
    )
    .unwrap();
    comp.set_frame_interval(Duration::from_millis(0));
    (comp, writer)
}

// -- tests -----------------------------------------------------------

#[test]
fn wayland_window_shows_in_frame_and_receives_keys() {
    let socket_path = format!("/tmp/rust-compositor-wayland-1-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&socket_path);
    let (cmd_tx, ev_rx) = spawn_client(&socket_path);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Ready)
    })
    .expect("client never became ready");

    // A 200x100 red window, centered at (412, 334).
    cmd_tx
        .send(ClientCmd::Open {
            title: "red".to_string(),
            width: 200,
            height: 100,
            pixels: solid_argb(200, 100, 0x00, 0x00, 0xFF),
        })
        .unwrap();
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == [0xFF, 0x00, 0x00, 0xFF])
            .unwrap_or(false)
    });
    assert!(shown, "red window never appeared in the frame");
    // Outside the window the desktop chrome shows through.
    let px = last_frame_pixels(&comp).unwrap();
    assert_eq!(px_at(&px, 1024, 100, 700), [0x2E, 0x2E, 0x2E, 0xFF]);

    // The client must have keyboard focus before keys arrive.
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Entered)
    })
    .expect("client never got keyboard enter");

    // KEY_A press (evdev 30) arrives as Wayland key 30: the
    // wl_keyboard key field is the raw evdev code by protocol
    // (clients add 8 themselves for XKB lookup). Sending
    // evdev+8 here is what made every key dead on KWin.
    rustix::io::write(&input_writer, &key_bytes(30, 1)).unwrap();
    let key = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Key { .. })
    })
    .expect("no key event reached the client");
    assert_eq!(key, ClientEvent::Key { code: 30, state: 1 });
    // And the release.
    rustix::io::write(&input_writer, &key_bytes(30, 0)).unwrap();
    let key = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Key { code: 30, state: 0 })
    })
    .expect("no key release reached the client");
    assert_eq!(key, ClientEvent::Key { code: 30, state: 0 });

    // Disconnect: the window leaves the frame (the purple square
    // of the first frame shows through the center again).
    cmd_tx.send(ClientCmd::Disconnect).unwrap();
    let gone = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == [0xCF, 0x7D, 0xFF, 0xFF])
            .unwrap_or(false)
    });
    assert!(gone, "window did not leave the frame after disconnect");
}

#[test]
fn wayland_two_windows_stack_and_disconnect() {
    let socket_path = format!("/tmp/rust-compositor-wayland-2-{}.sock", std::process::id());
    let (mut comp, _input_writer) = make_compositor(&socket_path);
    let (cmd_a, ev_a) = spawn_client(&socket_path);
    let (cmd_b, ev_b) = spawn_client(&socket_path);
    for rx in [&ev_a, &ev_b] {
        wait_event(&mut comp, rx, Duration::from_secs(5), |e| {
            matches!(e, ClientEvent::Ready)
        })
        .expect("client never became ready");
    }

    cmd_a
        .send(ClientCmd::Open {
            title: "red".to_string(),
            width: 200,
            height: 100,
            pixels: solid_argb(200, 100, 0x00, 0x00, 0xFF),
        })
        .unwrap();
    // Sequence the opens: wait for red in the frame before
    // opening green, so green maps second and is on top.
    // (The two clients race otherwise, and the stacking order
    // would be whichever mapped first.)
    let red = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == [0xFF, 0x00, 0x00, 0xFF])
            .unwrap_or(false)
    });
    assert!(red, "first window never appeared in the frame");
    cmd_b
        .send(ClientCmd::Open {
            title: "green".to_string(),
            width: 100,
            height: 50,
            pixels: solid_argb(100, 50, 0x00, 0xFF, 0x00),
        })
        .unwrap();
    // Both patterns present: green (later, on top) at the center,
    // red where only the red window reaches.
    let both = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, 384) == [0x00, 0xFF, 0x00, 0xFF]
                    && px_at(&px, 1024, 420, 340) == [0xFF, 0x00, 0x00, 0xFF]
            })
            .unwrap_or(false)
    });
    assert!(both, "both windows never appeared in the frame");

    // The second client disconnects: green goes, red stays (and
    // takes the center back).
    cmd_b.send(ClientCmd::Disconnect).unwrap();
    let red_only = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, 384) == [0xFF, 0x00, 0x00, 0xFF]
                    && px_at(&px, 1024, 420, 340) == [0xFF, 0x00, 0x00, 0xFF]
            })
            .unwrap_or(false)
    });
    assert!(
        red_only,
        "first window did not survive the second disconnect"
    );

    // The first client disconnects: the desktop chrome returns.
    cmd_a.send(ClientCmd::Disconnect).unwrap();
    let none = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == [0xCF, 0x7D, 0xFF, 0xFF])
            .unwrap_or(false)
    });
    assert!(none, "windows did not all leave the frame");
}

#[test]
fn wayland_pointer_motion_button_and_axis() {
    let socket_path = format!(
        "/tmp/rust-compositor-wayland-ptr-{}.sock",
        std::process::id()
    );
    let (mut comp, input_writer) = make_compositor(&socket_path);
    let (cmd_tx, ev_rx) = spawn_client(&socket_path);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Ready)
    })
    .expect("client never became ready");

    // A 200x100 window, centered at (412, 334). The pointer
    // starts at the output center (512, 384) — inside the
    // window at surface-local (100, 50).
    cmd_tx
        .send(ClientCmd::Open {
            title: "ptr".to_string(),
            width: 200,
            height: 100,
            pixels: solid_argb(200, 100, 0x00, 0x00, 0xFF),
        })
        .unwrap();
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == [0xFF, 0x00, 0x00, 0xFF])
            .unwrap_or(false)
    });
    assert!(shown, "window never appeared in the frame");

    // Enter arrives with surface-local coordinates once the
    // window maps under the pointer.
    let entered = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::PointerEntered { .. })
    })
    .expect("client never got pointer enter");
    assert_eq!(entered, ClientEvent::PointerEntered { x: 100.0, y: 50.0 });

    // Relative motion: +10 x, -20 y moves the pointer to
    // surface-local (110, 30).
    rustix::io::write(&input_writer, &event_bytes(2, 0, 10)).unwrap(); // REL_X
    rustix::io::write(&input_writer, &event_bytes(2, 1, -20)).unwrap(); // REL_Y
    let moved = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, ClientEvent::PointerMotion { x, y } if *x == 110.0 && *y == 30.0),
    );
    assert_eq!(
        moved,
        Some(ClientEvent::PointerMotion { x: 110.0, y: 30.0 }),
        "relative motion did not reach the client"
    );

    // Absolute position: (450, 400) global is (38, 66) local.
    rustix::io::write(&input_writer, &event_bytes(3, 0, 450)).unwrap(); // ABS_X
    rustix::io::write(&input_writer, &event_bytes(3, 1, 400)).unwrap(); // ABS_Y
    let moved = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, ClientEvent::PointerMotion { x, y } if *x == 38.0 && *y == 66.0),
    );
    assert_eq!(
        moved,
        Some(ClientEvent::PointerMotion { x: 38.0, y: 66.0 }),
        "absolute position did not reach the client"
    );

    // Left-button press + release (evdev BTN_LEFT 0x110).
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap();
    let pressed = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::PointerButton { .. })
    })
    .expect("no pointer button event reached the client");
    assert_eq!(
        pressed,
        ClientEvent::PointerButton {
            button: 0x110,
            state: 1
        }
    );
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    let released = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(
            e,
            ClientEvent::PointerButton {
                button: 0x110,
                state: 0
            }
        )
    });
    assert_eq!(
        released,
        Some(ClientEvent::PointerButton {
            button: 0x110,
            state: 0
        }),
        "button release did not reach the client"
    );

    // Wheel: evdev REL_WHEEL +1 is one step up, which is a
    // wl_pointer vertical axis of -10 units (axis is positive
    // scrolling down; evdev is positive scrolling up).
    rustix::io::write(&input_writer, &event_bytes(2, 8, 1)).unwrap(); // REL_WHEEL
    let axis = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::PointerAxis { .. })
    })
    .expect("no pointer axis event reached the client");
    assert_eq!(
        axis,
        ClientEvent::PointerAxis {
            vertical: true,
            value: -10.0
        }
    );

    // Motion off the window (REL_X -600 clamps x to 0, outside
    // the window's 412..612 range) sends leave.
    rustix::io::write(&input_writer, &event_bytes(2, 0, -600)).unwrap();
    let left = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::PointerLeft)
    });
    assert!(left.is_some(), "pointer leave never arrived");

    cmd_tx.send(ClientCmd::Disconnect).unwrap();
}

#[test]
fn wayland_unsupported_shm_format_kills_the_client() {
    let socket_path = format!("/tmp/rust-compositor-wayland-3-{}.sock", std::process::id());
    let (mut comp, _input_writer) = make_compositor(&socket_path);
    let (cmd_tx, ev_rx) = spawn_client(&socket_path);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Ready)
    })
    .expect("client never became ready");

    cmd_tx
        .send(ClientCmd::OpenBadFormat {
            width: 64,
            height: 64,
        })
        .unwrap();
    // The server posts wl_shm.error; the client's dispatch fails
    // and the thread reports it.
    let err = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Error(_))
    });
    assert!(err.is_some(), "bad shm format did not kill the client");
}
