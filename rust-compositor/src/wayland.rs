//! The Wayland server: the first slice of the client protocol.
//!
//! The compositor creates a Wayland socket and serves
//! `wl_compositor` + `wl_surface`, `wl_shm` (shm buffers first —
//! dmabuf is a later piece), `wl_seat` + `wl_keyboard`, and
//! `xdg_wm_base` + `xdg_surface` + `xdg_toplevel`, using the
//! `wayland-server` crate (pure Rust — it is NOT the part of
//! smithay that failed to build; smithay itself is deliberately
//! NOT a dependency).
//!
//! What a client gets:
//! - A surface + toplevel it can attach an shm buffer to; on
//!   commit the buffer's pixels land in the frame at the window's
//!   position (see [`crate::windows`] for the placement rule).
//!   The initial xdg configure is sent only after the client's
//!   first commit following `get_toplevel`, as xdg-shell
//!   requires and KWin enforces — a client that skips that
//!   initial commit is never configured.
//! - Keyboard focus when its toplevel is the topmost mapped
//!   window: `wl_keyboard.enter` on focus, `key` events for every
//!   evdev key the compositor reads, `leave` when focus moves.
//!   Key codes on the wire are raw evdev codes, as the protocol
//!   specifies — clients add 8 themselves for XKB keymap lookup.
//!   (Sending evdev+8 here paired with clients that expected it,
//!   and every key was dead on KWin, which sends evdev.)
//! - Damage is honored, as KWin honors it: on a commit to an
//!   already-mapped window, only the damaged regions of the new
//!   buffer replace the stored pixels. A client that commits
//!   without damage repaints nothing — deliberately strict, so
//!   our own clients cannot pass here and look frozen (hover and
//!   keyboard changes never repainting) on a real compositor.
//! - Pointer focus when its toplevel is the topmost mapped
//!   window under the pointer: `wl_pointer.enter` / `leave` /
//!   `motion` / `button` / `axis` from the evdev `EV_REL` /
//!   `EV_ABS` / button events the compositor reads. The pointer
//!   starts at the output center; relative motion accumulates,
//!   absolute position sets it, both clamped to the output.
//! - Frame callbacks: `wl_callback.done` fires after the frame
//!   the commit landed in is presented.
//!
//! What it does NOT get (later pieces, stated plainly): dmabuf,
//! popups, window move/resize, multi-window layout, touch, drag,
//! or multi-pointer. The keymap sent to keyboards is minimal
//! (base symbols only — see `KEYMAP`).

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use wayland_backend::protocol::WEnum;
use wayland_backend::server::ClientId;
use wayland_protocols::xdg::shell::server::{
    xdg_popup::XdgPopup, xdg_positioner::XdgPositioner, xdg_surface, xdg_surface::XdgSurface,
    xdg_toplevel, xdg_toplevel::XdgToplevel, xdg_wm_base, xdg_wm_base::XdgWmBase,
};
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::protocol::wl_callback::WlCallback;
use wayland_server::protocol::wl_compositor::{self, WlCompositor};
use wayland_server::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_server::protocol::wl_pointer::{self, WlPointer};
use wayland_server::protocol::wl_region::WlRegion;
use wayland_server::protocol::wl_seat::{self, WlSeat};
use wayland_server::protocol::wl_shm::{self, WlShm};
use wayland_server::protocol::wl_shm_pool::{self, WlShmPool};
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::protocol::wl_touch::WlTouch;
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
    Resource,
};

use crate::frame::Frame;
use crate::input::{KeyEvent, KeyState, PointerEvent, ABS_X, ABS_Y, REL_HWHEEL, REL_WHEEL};
use crate::windows::{BufferSpec, WindowManager};

/// The Wayland socket path when no flag overrides it:
/// `$XDG_RUNTIME_DIR/wayland-0`, or `/run/wayland-0` when the
/// runtime dir is unset.
pub fn default_socket_path() -> String {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(dir) if !dir.is_empty() => format!("{dir}/wayland-0"),
        _ => "/run/wayland-0".to_string(),
    }
}

/// A minimal XKB keymap: every key the compositor knows, one
/// base symbol each (letters get their shifted symbol too).
/// The codes in the keymap are XKB keycodes (evdev codes + 8) —
/// that offset belongs to the keymap only. The `key` events and
/// the `enter` pressed-keys list carry raw evdev codes, as the
/// protocol specifies; clients add 8 for keymap lookup. There
/// is no text rendering in this slice, so the map only has to
/// be valid enough for a real client to compile it — a richer
/// keymap (full symbols, compose, layouts) is a later piece.
const KEYMAP: &str = r#"xkb_keymap {
  xkb_keycodes "minimal" {
    minimum = 8;
    maximum = 255;
    <ESC> = 9;
    <AE01> = 10; <AE02> = 11; <AE03> = 12; <AE04> = 13; <AE05> = 14;
    <AE06> = 15; <AE07> = 16; <AE08> = 17; <AE09> = 18; <AE10> = 19;
    <AE11> = 20; <AE12> = 21;
    <BKSP> = 22; <TAB> = 23;
    <Q> = 24; <W> = 25; <E> = 26; <R> = 27; <T> = 28; <Y> = 29;
    <U> = 30; <I> = 31; <O> = 32; <P> = 33;
    <RTRN> = 36; <LCTL> = 37;
    <A> = 38; <S> = 39; <D> = 40; <F> = 41; <G> = 42; <H> = 43;
    <J> = 44; <K> = 45; <L> = 46;
    <LFSH> = 50;
    <Z> = 52; <X> = 53; <C> = 54; <V> = 55; <B> = 56; <N> = 57; <M> = 58;
    <RTSH> = 62; <LALT> = 64; <SPCE> = 65;
    <F1> = 67; <F2> = 68; <F3> = 69; <F4> = 70; <F5> = 71;
    <F6> = 72; <F7> = 73; <F8> = 74; <F9> = 75; <F10> = 76;
    <RCTL> = 105; <RALT> = 108;
    <UP> = 111; <LEFT> = 113; <RGHT> = 114; <DOWN> = 116;
    <LWIN> = 133; <RWIN> = 134;
  };
  xkb_types "complete" {
    virtual_modifiers NoSymbol;
    type "ONE_LEVEL" {
      modifiers = none;
      level_name[Level1] = "Any";
    };
    type "TWO_LEVEL" {
      modifiers = Shift;
      map[Shift] = Level2;
      level_name[Level1] = "Base";
      level_name[Level2] = "Shift";
    };
  };
  xkb_compat "complete" {
    virtual_modifiers NoSymbol;
    interpret Any + AnyOfOrNone(all) {
      action = NoAction();
    };
  };
  xkb_symbols "pc" {
    key <ESC>  { [ Escape ] };
    key <AE01> { [ 1, exclam ] }; key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] }; key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] }; key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] }; key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] }; key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] }; key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };
    key <TAB>  { [ Tab ] };
    key <Q> { [ q, Q ] }; key <W> { [ w, W ] }; key <E> { [ e, E ] };
    key <R> { [ r, R ] }; key <T> { [ t, T ] }; key <Y> { [ y, Y ] };
    key <U> { [ u, U ] }; key <I> { [ i, I ] }; key <O> { [ o, O ] };
    key <P> { [ p, P ] };
    key <RTRN> { [ Return ] };
    key <LCTL> { [ Control_L ] };
    key <A> { [ a, A ] }; key <S> { [ s, S ] }; key <D> { [ d, D ] };
    key <F> { [ f, F ] }; key <G> { [ g, G ] }; key <H> { [ h, H ] };
    key <J> { [ j, J ] }; key <K> { [ k, K ] }; key <L> { [ l, L ] };
    key <LFSH> { [ Shift_L ] };
    key <Z> { [ z, Z ] }; key <X> { [ x, X ] }; key <C> { [ c, C ] };
    key <V> { [ v, V ] }; key <B> { [ b, B ] }; key <N> { [ n, N ] };
    key <M> { [ m, M ] };
    key <RTSH> { [ Shift_R ] };
    key <LALT> { [ Alt_L ] };
    key <SPCE> { [ space ] };
    key <F1> { [ F1 ] }; key <F2> { [ F2 ] }; key <F3> { [ F3 ] };
    key <F4> { [ F4 ] }; key <F5> { [ F5 ] }; key <F6> { [ F6 ] };
    key <F7> { [ F7 ] }; key <F8> { [ F8 ] }; key <F9> { [ F9 ] };
    key <F10> { [ F10 ] };
    key <RCTL> { [ Control_R ] };
    key <RALT> { [ Alt_R ] };
    key <UP> { [ Up ] }; key <LEFT> { [ Left ] };
    key <RGHT> { [ Right ] }; key <DOWN> { [ Down ] };
    key <LWIN> { [ Super_L ] }; key <RWIN> { [ Super_R ] };
    modifier_map Shift { <LFSH>, <RTSH> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1 { <LALT>, <RALT> };
    modifier_map Mod4 { <LWIN>, <RWIN> };
  };
};
"#;

/// A memfd holding [`KEYMAP`], rewound to offset 0 so the
/// client's read gets the whole map (the fd is duplicated by
/// SCM_RIGHTS, so the file offset is shared — a write leaves it
/// at the end, and the client would read EOF without the seek).
fn keymap_fd() -> Result<OwnedFd, String> {
    let fd = rustix::fs::memfd_create("rust-compositor-keymap", rustix::fs::MemfdFlags::empty())
        .map_err(|e| format!("memfd: {e}"))?;
    let mut written = 0usize;
    while written < KEYMAP.len() {
        match rustix::io::write(&fd, &KEYMAP.as_bytes()[written..]) {
            Ok(0) => return Err("short write to keymap memfd".to_string()),
            Ok(n) => written += n,
            Err(e) => return Err(format!("write keymap: {e}")),
        }
    }
    // Rewind via a borrowed `File` (its `Seek` is the stable API
    // for this; the fd comes back out unchanged).
    use std::io::Seek;
    let mut file = std::fs::File::from(fd);
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| format!("seek keymap: {e}"))?;
    Ok(OwnedFd::from(file))
}

/// Encode keycodes for a `wl_keyboard.enter` keys array: the wire
/// format is an array of uint32s, little-endian.
fn keys_bytes(codes: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(codes.len() * 4);
    for code in codes {
        out.extend_from_slice(&code.to_ne_bytes());
    }
    out
}

/// The server state: windows, keyboards, pointers, serials,
/// focus.
pub struct WaylandState {
    pub windows: WindowManager,
    /// Keyboards per client (a client may bind more than one).
    keyboards: HashMap<ClientId, Vec<WlKeyboard>>,
    /// Pointers per client (a client may bind more than one).
    pointers: HashMap<ClientId, Vec<WlPointer>>,
    /// Pointer position in output coordinates. `f64`: relative
    /// motion accumulates in sub-pixel steps, and the position
    /// is clamped to the output on every update.
    pointer_pos: (f64, f64),
    /// evdev button codes currently held down.
    pointer_buttons: HashSet<u16>,
    /// The window under the pointer: (surface id, client,
    /// surface). Independent of keyboard focus — the pointer
    /// follows the topmost window under its position, even when
    /// that is not the keyboard-focused window.
    pointer_focus: Option<(wayland_backend::server::ObjectId, ClientId, WlSurface)>,
    serial: u32,
    /// evdev codes currently held down (for `enter`'s key list).
    pressed_keys: HashSet<u16>,
    start: Instant,
    /// The focused window: (surface id, client, surface).
    focused: Option<(wayland_backend::server::ObjectId, ClientId, WlSurface)>,
}

impl WaylandState {
    pub fn new(output_size: (u32, u32)) -> Self {
        Self {
            windows: WindowManager::new(output_size),
            keyboards: HashMap::new(),
            pointers: HashMap::new(),
            // The pointer starts at the output center, so the
            // first motion is relative to a sane place.
            pointer_pos: (output_size.0 as f64 / 2.0, output_size.1 as f64 / 2.0),
            pointer_buttons: HashSet::new(),
            pointer_focus: None,
            serial: 0,
            pressed_keys: HashSet::new(),
            start: Instant::now(),
            focused: None,
        }
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        if self.serial == 0 {
            self.serial = 1;
        }
        self.serial
    }

    fn time_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    /// Recompute focus after a dispatch: the topmost mapped
    /// window. A change sends `leave` to the old client's
    /// keyboards and `enter` to the new client's keyboards (with
    /// the keys currently held down). Resources that died with
    /// their client are already gone from `keyboards`, so nothing
    /// is ever sent to a dead client.
    fn update_focus(&mut self) {
        let new_focus = self
            .windows
            .focused()
            .map(|w| (w.surface_id.clone(), w.client_id.clone(), w.surface.clone()));
        let new_id = new_focus.as_ref().map(|(id, _, _)| id.clone());
        let old_id = self.focused.as_ref().map(|(id, _, _)| id.clone());
        if new_id == old_id {
            return;
        }
        let serial = self.next_serial();
        if let Some((_, old_client, old_surface)) = self.focused.take() {
            if let Some(keyboards) = self.keyboards.get(&old_client) {
                for kb in keyboards {
                    kb.leave(serial, &old_surface);
                }
            }
        }
        if let Some((_, new_client, new_surface)) = &new_focus {
            if let Some(keyboards) = self.keyboards.get(new_client) {
                // Pressed keys are raw evdev codes on the wire,
                // like the `key` event itself.
                let keys: Vec<u32> = self.pressed_keys.iter().map(|c| *c as u32).collect();
                for kb in keyboards {
                    kb.enter(serial, new_surface, keys_bytes(&keys));
                }
            }
        }
        self.focused = new_focus;
    }

    /// Register a keyboard: send its keymap + repeat info now,
    /// and `enter` immediately if its client already owns the
    /// focused surface.
    fn add_keyboard(&mut self, client_id: ClientId, keyboard: WlKeyboard) {
        match keymap_fd() {
            Ok(fd) => {
                keyboard.keymap(
                    wl_keyboard::KeymapFormat::XkbV1,
                    fd.as_fd(),
                    KEYMAP.len() as u32,
                );
            }
            Err(e) => println!("[wayland] cannot build keymap fd: {e}"),
        }
        keyboard.repeat_info(25, 500);
        self.keyboards
            .entry(client_id.clone())
            .or_default()
            .push(keyboard.clone());
        // Clone the focus triple first: the enter below needs a
        // serial (a mutable borrow) while the surface is borrowed.
        if let Some((_, focus_client, surface)) = self.focused.clone() {
            if focus_client == client_id {
                let serial = self.next_serial();
                let keys: Vec<u32> = self.pressed_keys.iter().map(|c| *c as u32).collect();
                keyboard.enter(serial, &surface, keys_bytes(&keys));
            }
        }
    }

    fn remove_keyboard(
        &mut self,
        client_id: ClientId,
        keyboard_id: &wayland_backend::server::ObjectId,
    ) {
        if let Some(keyboards) = self.keyboards.get_mut(&client_id) {
            keyboards.retain(|kb| &kb.id() != keyboard_id);
            if keyboards.is_empty() {
                self.keyboards.remove(&client_id);
            }
        }
    }

    /// Register a pointer: send `enter` immediately if its
    /// client already owns the surface under the pointer.
    fn add_pointer(&mut self, client_id: ClientId, pointer: WlPointer) {
        self.pointers
            .entry(client_id.clone())
            .or_default()
            .push(pointer.clone());
        if let Some((surface_id, focus_client, surface)) = self.pointer_focus.clone() {
            if focus_client == client_id {
                let serial = self.next_serial();
                let (lx, ly) = self.pointer_local(&surface_id);
                pointer.enter(serial, &surface, lx, ly);
            }
        }
    }

    fn remove_pointer(
        &mut self,
        client_id: ClientId,
        pointer_id: &wayland_backend::server::ObjectId,
    ) {
        if let Some(pointers) = self.pointers.get_mut(&client_id) {
            pointers.retain(|p| &p.id() != pointer_id);
            if pointers.is_empty() {
                self.pointers.remove(&client_id);
            }
        }
    }

    /// Surface-local pointer coordinates for a surface id: the
    /// global position minus the window's placed origin.
    fn pointer_local(&self, surface_id: &wayland_backend::server::ObjectId) -> (f64, f64) {
        match self.windows.window(surface_id) {
            Some(w) => (
                self.pointer_pos.0 - w.x.max(0) as f64,
                self.pointer_pos.1 - w.y.max(0) as f64,
            ),
            None => self.pointer_pos,
        }
    }

    /// Recompute which window the pointer is over after a move
    /// or a map/unmap. A change sends `leave` to the old
    /// window's client's pointers and `enter` to the new
    /// window's client's pointers (with surface-local
    /// coordinates). No change, no events.
    fn update_pointer_focus(&mut self) {
        let pos = self.pointer_pos;
        let new_focus = self
            .windows
            .window_at(pos.0, pos.1)
            .map(|w| (w.surface_id.clone(), w.client_id.clone(), w.surface.clone()));
        let new_id = new_focus.as_ref().map(|(id, _, _)| id.clone());
        let old_id = self.pointer_focus.as_ref().map(|(id, _, _)| id.clone());
        if new_id == old_id {
            return;
        }
        let serial = self.next_serial();
        if let Some((_, old_client, old_surface)) = self.pointer_focus.take() {
            if let Some(pointers) = self.pointers.get(&old_client).cloned() {
                for p in &pointers {
                    p.leave(serial, &old_surface);
                }
            }
        }
        if let Some((surface_id, new_client, new_surface)) = &new_focus {
            if let Some(pointers) = self.pointers.get(new_client).cloned() {
                let (lx, ly) = self.pointer_local(surface_id);
                for p in &pointers {
                    p.enter(serial, new_surface, lx, ly);
                }
            }
        }
        self.pointer_focus = new_focus;
    }

    /// The pointer moved: recompute focus, then send `motion`
    /// (with surface-local coordinates) to the focused
    /// window's client's pointers, followed by `frame` on
    /// version 5+ pointers.
    fn pointer_moved(&mut self) {
        self.update_pointer_focus();
        let Some((surface_id, client_id, _)) = self.pointer_focus.clone() else {
            return;
        };
        let Some(pointers) = self.pointers.get(&client_id).cloned() else {
            return;
        };
        let (lx, ly) = self.pointer_local(&surface_id);
        let time = self.time_ms();
        for p in &pointers {
            p.motion(time, lx, ly);
            if p.version() >= 5 {
                p.frame();
            }
        }
    }

    /// A pointer button press/release: update the held set and
    /// send `button` to the focused window's client's pointers
    /// (the evdev code is the Wayland button code). With no
    /// window under the pointer the press is dropped — a button
    /// without a preceding `enter` would be a protocol error.
    fn pointer_button(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.pointer_buttons.insert(code);
        } else {
            self.pointer_buttons.remove(&code);
        }
        let Some((_, client_id, _)) = self.pointer_focus.clone() else {
            return;
        };
        let Some(pointers) = self.pointers.get(&client_id).cloned() else {
            return;
        };
        let serial = self.next_serial();
        let time = self.time_ms();
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        for p in &pointers {
            p.button(serial, time, code as u32, state);
            if p.version() >= 5 {
                p.frame();
            }
        }
    }

    /// A wheel step: send `axis` (plus `axis_discrete` on
    /// version 5+ pointers) to the focused window's client's
    /// pointers. One discrete step is 10 scroll units — the
    /// convention libinput and weston use, so a client that
    /// divides by 10 gets the click count back.
    ///
    /// Sign conversion: evdev `REL_WHEEL` is positive when the
    /// wheel rotates up, but `wl_pointer` axis is positive when
    /// scrolling down, so vertical steps are negated here.
    /// `REL_HWHEEL` and the horizontal axis are both positive
    /// to the right, so horizontal steps pass through. (Passing
    /// vertical steps through unnegated inverted the wheel for
    /// any standard client; our own clients followed the
    /// wl_pointer convention, so they scrolled the wrong way
    /// through this compositor and the right way on KWin.)
    fn pointer_axis(&mut self, axis: u16, steps: i32) {
        let (axis, steps) = match axis {
            REL_WHEEL => (wl_pointer::Axis::VerticalScroll, -steps),
            REL_HWHEEL => (wl_pointer::Axis::HorizontalScroll, steps),
            _ => return,
        };
        let Some((_, client_id, _)) = self.pointer_focus.clone() else {
            return;
        };
        let Some(pointers) = self.pointers.get(&client_id).cloned() else {
            return;
        };
        let time = self.time_ms();
        let value = steps as f64 * 10.0;
        for p in &pointers {
            p.axis(time, axis, value);
            if p.version() >= 5 {
                p.axis_discrete(axis, steps);
                p.frame();
            }
        }
    }

    /// Apply evdev pointer events in order: relative motion
    /// accumulates, absolute position sets, both clamped to the
    /// output; buttons and wheel go straight through. A client
    /// that never binds `wl_pointer` is unaffected, and so is a
    /// client whose window is not under the pointer.
    fn send_pointer_events(&mut self, events: &[PointerEvent]) {
        let (w, h) = self.windows.output_size();
        for ev in events {
            match *ev {
                PointerEvent::Relative { dx, dy } => {
                    let nx = (self.pointer_pos.0 + dx as f64).clamp(0.0, (w - 1) as f64);
                    let ny = (self.pointer_pos.1 + dy as f64).clamp(0.0, (h - 1) as f64);
                    if (nx, ny) != self.pointer_pos {
                        self.pointer_pos = (nx, ny);
                        self.pointer_moved();
                    }
                }
                PointerEvent::Absolute { axis, value } => {
                    let (mut nx, mut ny) = self.pointer_pos;
                    if axis == ABS_X {
                        nx = (value as f64).clamp(0.0, (w - 1) as f64);
                    } else if axis == ABS_Y {
                        ny = (value as f64).clamp(0.0, (h - 1) as f64);
                    } else {
                        continue;
                    }
                    if (nx, ny) != self.pointer_pos {
                        self.pointer_pos = (nx, ny);
                        self.pointer_moved();
                    }
                }
                PointerEvent::Button { code, pressed } => self.pointer_button(code, pressed),
                PointerEvent::Axis { axis, steps } => self.pointer_axis(axis, steps),
            }
        }
    }
}

/// Per-client data for the display: nothing to track — windows
/// and keyboards are cleaned up by their resources'
/// `destroyed` callbacks.
struct ClientData;

impl wayland_backend::server::ClientData for ClientData {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(
        &self,
        _client_id: ClientId,
        _reason: wayland_backend::server::DisconnectReason,
    ) {
    }
    fn debug(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientData").finish()
    }
}

/// The Wayland server: a display, its listening socket, and the
/// state. Owned by the [`crate::Compositor`] when the
/// `--wayland` flag is given.
pub struct WaylandServer {
    display: Display<WaylandState>,
    socket: ListeningSocket,
    socket_path: String,
    state: WaylandState,
}

impl WaylandServer {
    /// Bind the socket and advertise the globals. A socket that
    /// cannot be bound (missing directory, no permission, already
    /// in use) is a clean error, never a panic.
    pub fn new(socket_path: &str, output_size: (u32, u32)) -> Result<Self, String> {
        let display =
            Display::new().map_err(|e| format!("cannot create Wayland display: {e:?}"))?;
        let dh = display.handle();
        dh.create_global::<WaylandState, WlCompositor, ()>(4, ());
        dh.create_global::<WaylandState, WlShm, ()>(1, ());
        dh.create_global::<WaylandState, WlSeat, ()>(5, ());
        dh.create_global::<WaylandState, XdgWmBase, ()>(3, ());
        let socket = ListeningSocket::bind_absolute(PathBuf::from(socket_path))
            .map_err(|e| format!("cannot bind Wayland socket {socket_path}: {e:?}"))?;
        println!("[wayland] listening on {socket_path}");
        Ok(Self {
            display,
            socket,
            socket_path: socket_path.to_string(),
            state: WaylandState::new(output_size),
        })
    }

    /// The socket path this server listens on.
    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    /// The windows, for tests.
    pub fn windows(&self) -> &WindowManager {
        &self.state.windows
    }

    /// One server step, called from the compositor's frame step:
    /// accept new clients, dispatch their requests (non-blocking
    /// — the display's poll has a zero timeout), recompute focus,
    /// and flush outgoing events. A dispatch or flush failure is
    /// logged, never fatal: one bad client must not kill the
    /// compositor.
    pub fn dispatch(&mut self) {
        loop {
            match self.socket.accept() {
                Ok(Some(stream)) => {
                    if let Err(e) = self
                        .display
                        .handle()
                        .insert_client(stream, Arc::new(ClientData))
                    {
                        println!("[wayland] cannot accept client: {e}");
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    println!("[wayland] accept failed: {e}");
                    break;
                }
            }
        }
        if let Err(e) = self.display.dispatch_clients(&mut self.state) {
            println!("[wayland] dispatch failed: {e}");
        }
        self.state.update_focus();
        self.state.update_pointer_focus();
        if let Err(e) = self.display.flush_clients() {
            println!("[wayland] flush failed: {e}");
        }
    }

    /// Paste the mapped windows' pixels into the frame. Called
    /// every frame step, after dispatch.
    pub fn compose_into(&mut self, frame: &mut Frame) {
        frame.images = self.state.windows.images();
    }

    /// Fire the frame callbacks whose commits landed in the frame
    /// just presented. Called after a successful present; a
    /// failed present leaves them pending for the next one.
    pub fn fire_frame_callbacks(&mut self) {
        let callbacks = self.state.windows.drain_frame_callbacks();
        if callbacks.is_empty() {
            return;
        }
        let time = self.state.time_ms();
        for callback in callbacks {
            callback.done(time);
        }
        if let Err(e) = self.display.flush_clients() {
            println!("[wayland] flush failed: {e}");
        }
    }

    /// Forward evdev pointer events to the pointer clients:
    /// relative motion accumulates, absolute position sets
    /// (both clamped to the output), buttons and wheel go
    /// through to the window under the pointer. With no window
    /// under the pointer the events are dropped.
    pub fn send_pointer_events(&mut self, events: &[PointerEvent]) {
        if events.is_empty() {
            return;
        }
        self.state.send_pointer_events(events);
        if let Err(e) = self.display.flush_clients() {
            println!("[wayland] flush failed: {e}");
        }
    }

    /// Forward an evdev key to the focused client's keyboards.
    /// With no focused window the key is dropped (it still
    /// reaches the compositor's own `handled_keys` — the shell
    /// owns unfocused keys later).
    pub fn send_key(&mut self, key: KeyEvent) {
        match key.state {
            KeyState::Pressed | KeyState::Repeat => {
                self.state.pressed_keys.insert(key.code);
            }
            KeyState::Released => {
                self.state.pressed_keys.remove(&key.code);
            }
        }
        let Some((_, client_id, _)) = &self.state.focused else {
            return;
        };
        // Clone the keyboards first: sending needs a serial (a
        // mutable borrow) while the keyboards are borrowed.
        let Some(keyboards) = self.state.keyboards.get(client_id).cloned() else {
            return;
        };
        let serial = self.state.next_serial();
        let time = self.state.time_ms();
        let state = match key.state {
            KeyState::Pressed => wl_keyboard::KeyState::Pressed,
            KeyState::Released => wl_keyboard::KeyState::Released,
            KeyState::Repeat => wl_keyboard::KeyState::Repeated,
        };
        for keyboard in keyboards {
            // Raw evdev code on the wire; clients add 8 for XKB.
            keyboard.key(serial, time, key.code as u32, state);
        }
        if let Err(e) = self.display.flush_clients() {
            println!("[wayland] flush failed: {e}");
        }
    }
}

// -- globals -------------------------------------------------------

impl GlobalDispatch<WlCompositor, (), WaylandState> for WaylandState {
    fn bind(
        _state: &mut WaylandState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlCompositor>,
        _global_data: &(),
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        data_init.init(resource, ());
    }
}

impl GlobalDispatch<WlShm, (), WaylandState> for WaylandState {
    fn bind(
        _state: &mut WaylandState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlShm>,
        _global_data: &(),
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        let shm = data_init.init(resource, ());
        shm.format(wl_shm::Format::Argb8888);
        shm.format(wl_shm::Format::Xrgb8888);
    }
}

impl GlobalDispatch<WlSeat, (), WaylandState> for WaylandState {
    fn bind(
        _state: &mut WaylandState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlSeat>,
        _global_data: &(),
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        let seat = data_init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Keyboard | wl_seat::Capability::Pointer);
        seat.name("seat0".to_string());
    }
}

impl GlobalDispatch<XdgWmBase, (), WaylandState> for WaylandState {
    fn bind(
        _state: &mut WaylandState,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<XdgWmBase>,
        _global_data: &(),
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        data_init.init(resource, ());
    }
}

// -- wl_compositor / wl_surface / wl_region ------------------------

impl Dispatch<WlCompositor, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        client: &Client,
        _resource: &WlCompositor,
        request: <WlCompositor as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                let surface = data_init.init(id, ());
                state.windows.add_surface(surface, client.id());
            }
            wl_compositor::Request::CreateRegion { id } => {
                // Regions are accepted and ignored: no input
                // regions are honored in this slice.
                let _region: WlRegion = data_init.init(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        _client: &Client,
        resource: &WlSurface,
        request: <WlSurface as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        use wayland_server::protocol::wl_surface::Request;
        match request {
            Request::Destroy => {}
            Request::Attach { buffer, .. } => {
                state.windows.attach(&resource.id(), buffer.map(|b| b.id()));
            }
            Request::Damage {
                x,
                y,
                width,
                height,
            }
            | Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                // Damage is honored at commit time, as KWin
                // honors it: only damaged regions repaint. A
                // client that commits without damage changes
                // nothing on screen.
                state.windows.damage(&resource.id(), x, y, width, height);
            }
            Request::Frame { callback } => {
                let callback: WlCallback = data_init.init(callback, ());
                state.windows.add_frame_callback(&resource.id(), callback);
            }
            Request::SetOpaqueRegion { .. } | Request::SetInputRegion { .. } => {}
            Request::Commit => {
                state.windows.commit(&resource.id());
                // xdg-shell: the initial configure goes out only
                // after the client's first commit following
                // get_toplevel (a commit with no buffer). Sending
                // it at toplevel creation instead let our own
                // clients skip that commit and hang invisible on
                // spec-strict compositors (KWin) while every
                // in-process test passed.
                if let Some((xdg_surface, toplevel)) =
                    state.windows.take_initial_configure(&resource.id())
                {
                    // Initial configure: 0x0 means the client
                    // picks its size. The toplevel configure goes
                    // first, then the xdg_surface configure
                    // carrying the serial the client acks.
                    let serial = state.next_serial();
                    toplevel.configure(0, 0, vec![]);
                    xdg_surface.configure(serial);
                }
            }
            Request::SetBufferTransform { .. }
            | Request::SetBufferScale { .. }
            | Request::Offset { .. } => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut WaylandState, _client: ClientId, resource: &WlSurface, _data: &()) {
        state.windows.remove_surface(&resource.id());
    }
}

impl Dispatch<WlRegion, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &WlRegion,
        _request: <WlRegion as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
        // Regions are accepted and ignored.
    }
}

// -- wl_shm / wl_shm_pool / wl_buffer ------------------------------

impl Dispatch<WlShm, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        _client: &Client,
        _resource: &WlShm,
        request: <WlShm as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            let pool = data_init.init(id, ());
            state.windows.add_pool(pool.id(), fd, size);
        }
    }
}

impl Dispatch<WlShmPool, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        _client: &Client,
        resource: &WlShmPool,
        request: <WlShmPool as Resource>::Request,
        _data: &(),
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        match request {
            wl_shm_pool::Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let buffer = data_init.init(id, ());
                let format = match format {
                    WEnum::Value(f) => f,
                    WEnum::Unknown(v) => {
                        dh.post_error(resource, 0, format!("unsupported shm format {v}"));
                        return;
                    }
                };
                match state.windows.add_buffer(
                    &resource.id(),
                    buffer,
                    BufferSpec {
                        offset,
                        width,
                        height,
                        stride,
                        format,
                    },
                ) {
                    Ok(()) => {}
                    Err((code, message)) => {
                        dh.post_error(resource, code, message);
                    }
                }
            }
            wl_shm_pool::Request::Destroy => {}
            wl_shm_pool::Request::Resize { size } => {
                state.windows.resize_pool(&resource.id(), size);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut WaylandState, _client: ClientId, resource: &WlShmPool, _data: &()) {
        state.windows.remove_pool(&resource.id());
    }
}

impl Dispatch<WlBuffer, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &WlBuffer,
        _request: <WlBuffer as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }

    fn destroyed(state: &mut WaylandState, _client: ClientId, resource: &WlBuffer, _data: &()) {
        state.windows.remove_buffer(&resource.id());
    }
}

// -- wl_seat / wl_keyboard / wl_pointer / wl_touch -----------------

impl Dispatch<WlSeat, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        client: &Client,
        _resource: &WlSeat,
        request: <WlSeat as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        match request {
            wl_seat::Request::GetKeyboard { id } => {
                let keyboard = data_init.init(id, ());
                state.add_keyboard(client.id(), keyboard);
            }
            wl_seat::Request::GetPointer { id } => {
                let pointer = data_init.init(id, ());
                state.add_pointer(client.id(), pointer);
            }
            wl_seat::Request::GetTouch { id } => {
                let _touch: WlTouch = data_init.init(id, ());
            }
            wl_seat::Request::Release => {}
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &WlKeyboard,
        _request: <WlKeyboard as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }

    fn destroyed(state: &mut WaylandState, client: ClientId, resource: &WlKeyboard, _data: &()) {
        state.remove_keyboard(client, &resource.id());
    }
}

impl Dispatch<WlPointer, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &WlPointer,
        _request: <WlPointer as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }

    fn destroyed(state: &mut WaylandState, client: ClientId, resource: &WlPointer, _data: &()) {
        state.remove_pointer(client, &resource.id());
    }
}

impl Dispatch<WlTouch, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &WlTouch,
        _request: <WlTouch as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }
}

// -- xdg-shell -------------------------------------------------------

impl Dispatch<XdgWmBase, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        _client: &Client,
        _resource: &XdgWmBase,
        request: <XdgWmBase as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        match request {
            xdg_wm_base::Request::Destroy => {}
            xdg_wm_base::Request::CreatePositioner { id } => {
                // Positioners are accepted and ignored: no popups
                // in this slice.
                let _positioner: XdgPositioner = data_init.init(id, ());
            }
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                let xdg_surface = data_init.init(id, ());
                state.windows.add_xdg_surface(surface.id(), xdg_surface);
            }
            xdg_wm_base::Request::Pong { .. } => {}
            _ => {}
        }
    }
}

impl Dispatch<XdgSurface, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        _client: &Client,
        resource: &XdgSurface,
        request: <XdgSurface as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, WaylandState>,
    ) {
        match request {
            xdg_surface::Request::Destroy => {}
            xdg_surface::Request::GetToplevel { id } => {
                let Some(surface_id) = state.windows.xdg_surface_for(&resource.id()) else {
                    return;
                };
                let toplevel = data_init.init(id, ());
                state.windows.set_toplevel(surface_id, toplevel);
                // No configure yet: xdg-shell requires the client
                // to commit the surface once (with no buffer)
                // first. The initial configure is sent from the
                // wl_surface commit handler, like KWin does.
            }
            xdg_surface::Request::GetPopup { id, .. } => {
                // No popups in this slice: the resource is
                // accepted so the client does not get a protocol
                // error, but it is never configured.
                let _popup: XdgPopup = data_init.init(id, ());
            }
            xdg_surface::Request::SetWindowGeometry {
                x,
                y,
                width,
                height,
            } => {
                if let Some(surface_id) = state.windows.xdg_surface_for(&resource.id()) {
                    state.windows.set_geometry(&surface_id, x, y, width, height);
                }
            }
            xdg_surface::Request::AckConfigure { serial } => {
                if let Some(surface_id) = state.windows.xdg_surface_for(&resource.id()) {
                    state.windows.ack_configure(&surface_id, serial);
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut WaylandState, _client: ClientId, resource: &XdgSurface, _data: &()) {
        state.windows.remove_xdg_surface(&resource.id());
    }
}

impl Dispatch<XdgToplevel, (), WaylandState> for WaylandState {
    fn request(
        state: &mut WaylandState,
        _client: &Client,
        resource: &XdgToplevel,
        request: <XdgToplevel as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
        match request {
            xdg_toplevel::Request::Destroy => {}
            xdg_toplevel::Request::SetParent { .. } => {}
            xdg_toplevel::Request::SetTitle { title } => {
                if let Some(surface_id) = state.windows.surface_for_toplevel(&resource.id()) {
                    state.windows.set_title(&surface_id, title);
                }
            }
            xdg_toplevel::Request::SetAppId { app_id } => {
                if let Some(surface_id) = state.windows.surface_for_toplevel(&resource.id()) {
                    state.windows.set_app_id(&surface_id, app_id);
                }
            }
            // Move, resize, maximize, fullscreen, minimize: no
            // window management gestures in this slice — the
            // requests are accepted and ignored.
            xdg_toplevel::Request::ShowWindowMenu { .. }
            | xdg_toplevel::Request::Move { .. }
            | xdg_toplevel::Request::Resize { .. }
            | xdg_toplevel::Request::SetMaxSize { .. }
            | xdg_toplevel::Request::SetMinSize { .. }
            | xdg_toplevel::Request::SetMaximized
            | xdg_toplevel::Request::UnsetMaximized
            | xdg_toplevel::Request::SetFullscreen { .. }
            | xdg_toplevel::Request::UnsetFullscreen
            | xdg_toplevel::Request::SetMinimized => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut WaylandState, _client: ClientId, resource: &XdgToplevel, _data: &()) {
        state.windows.remove_toplevel(&resource.id());
    }
}

impl Dispatch<XdgPopup, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &XdgPopup,
        _request: <XdgPopup as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }
}

impl Dispatch<XdgPositioner, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &XdgPositioner,
        _request: <XdgPositioner as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }
}

impl Dispatch<WlCallback, (), WaylandState> for WaylandState {
    fn request(
        _state: &mut WaylandState,
        _client: &Client,
        _resource: &WlCallback,
        _request: <WlCallback as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, WaylandState>,
    ) {
    }
}
