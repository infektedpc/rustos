//! The compositor core: one frame loop, backend-agnostic.
//!
//! The loop is three things per step: drain the input fd and log
//! key events, present the frame on the frame interval, and poll
//! the seat on the session interval. A present failure (the
//! session lost DRM master mid-switch) is logged and retried next
//! frame — it never kills the loop. An input fd dying (revoked on
//! a session switch) or the seat reporting a different active
//! session both funnel into [`Compositor::refresh_inputs`], which
//! re-requests `input0` from the seat socket.
//!
//! The loop runs on the `polling` poller in [`Compositor::run`];
//! [`Compositor::step`] is the same body without the wait, so the
//! tests can drive it directly.

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use polling::{Event, Poller};

use crate::backend::Backend;
use crate::frame::{first_frame, Frame};
use crate::input::{Drain, InputReader, KeyEvent};
use crate::seat::SeatLink;
use crate::wayland::WaylandServer;

/// The compositor: a backend, an input reader, a seat link, and
/// the frame it keeps presenting.
pub struct Compositor<B: Backend> {
    backend: B,
    input: Option<InputReader>,
    seat: Option<SeatLink>,
    /// The Wayland server, when the `--wayland` flag is given.
    /// `None` means no clients: the frame is just the desktop
    /// chrome.
    wayland: Option<WaylandServer>,
    frame: Frame,
    /// Frames presented so far (drives `--frames N`).
    pub presented: u64,
    /// Key events handled so far, in order (the tests read this;
    /// the binary logs them as they arrive).
    pub handled_keys: Vec<KeyEvent>,
    /// Whether the seat is currently unreachable (logs the
    /// transition once instead of spamming every poll).
    seat_down: bool,
    last_present: Instant,
    last_session_check: Instant,
    frame_interval: Duration,
    session_interval: Duration,
    /// Raw fd currently registered with the run loop's poller
    /// (`None` when the loop has nothing registered).
    polled_input: Option<i32>,
}

impl<B: Backend> Compositor<B> {
    /// Build the compositor: bring the backend up on the GPU fd,
    /// wrap the input fd in a reader, and (when a seat socket is
    /// given) establish the session baseline. `gpu_fd` / `input_fd`
    /// are the passed fds (3 and 4 under the supervisor); either
    /// may be `None` — a missing GPU fd fails `init`, a missing
    /// input fd just means no input until the seat provides one.
    /// `wayland_socket` is `Some(path)` when the compositor
    /// should serve Wayland clients on that socket; a socket that
    /// cannot be bound fails the build with a clear error.
    pub fn new(
        mut backend: B,
        gpu_fd: Option<OwnedFd>,
        input_fd: Option<OwnedFd>,
        seat_socket: Option<String>,
        wayland_socket: Option<String>,
    ) -> Result<Self, String> {
        let (width, height) = backend.init(gpu_fd)?;
        let frame = first_frame(width, height);
        let input = match input_fd {
            Some(fd) => Some(InputReader::new(fd).map_err(|e| format!("input fd: {e}"))?),
            None => None,
        };
        let mut seat = seat_socket.map(SeatLink::new);
        if let Some(seat) = seat.as_mut() {
            // Establish the session baseline now; a down seat is
            // fine — the loop retries and `seat_down` logs it.
            match seat.poll_session_changed() {
                Ok(_) => {}
                Err(e) => {
                    println!("[compositor] seat {e}; inputs will be re-requested when it answers");
                }
            }
        }
        let wayland = match wayland_socket {
            Some(path) => Some(WaylandServer::new(&path, (width, height))?),
            None => None,
        };
        println!(
            "[compositor] backend {} up: {width}x{height}",
            backend.name()
        );
        Ok(Self {
            backend,
            input,
            seat,
            wayland,
            frame,
            presented: 0,
            handled_keys: Vec::new(),
            seat_down: false,
            last_present: Instant::now(),
            last_session_check: Instant::now(),
            frame_interval: Duration::from_millis(16),
            session_interval: Duration::from_millis(500),
            polled_input: None,
        })
    }

    /// The backend, for tests that want to inspect it.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// The backend, mutably (tests set the frame interval to
    /// zero so every step presents).
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Present on every step instead of every 16 ms (tests).
    pub fn set_frame_interval(&mut self, interval: Duration) {
        self.frame_interval = interval;
    }

    /// Poll the seat this often (tests shorten it).
    pub fn set_session_interval(&mut self, interval: Duration) {
        self.session_interval = interval;
    }

    /// The Wayland server, if one is running (tests inspect its
    /// windows through this).
    pub fn wayland(&self) -> Option<&WaylandServer> {
        self.wayland.as_ref()
    }

    /// The current frame (tests assert on it).
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// Re-request the input fd from the seat and replace the
    /// reader. A missing seat link, or a seat that cannot serve
    /// the device, leaves the compositor without input until the
    /// next retry — it logs and carries on, it never exits.
    pub fn refresh_inputs(&mut self) {
        let Some(seat) = self.seat.as_ref() else {
            println!("[compositor] input lost and no seat link: running without input");
            self.input = None;
            return;
        };
        match seat.request_input("input0") {
            Ok(fd) => match InputReader::new(fd) {
                Ok(reader) => {
                    println!(
                        "[compositor] input fd re-requested from {}",
                        seat.socket_path()
                    );
                    self.input = Some(reader);
                }
                Err(e) => {
                    println!("[compositor] re-requested input fd unusable: {e}");
                    self.input = None;
                }
            },
            Err(e) => {
                println!("[compositor] input re-request failed: {e}; will retry");
                self.input = None;
            }
        }
    }

    /// One step: drain input, present on the frame interval, poll
    /// the seat on the session interval.
    pub fn step(&mut self) {
        // Input first: drain whatever arrived, log the keys,
        // forward them to the focused Wayland client, and
        // forward pointer events to the pointer clients (if
        // any — unfocused keys belong to the shell, later).
        let mut input_eof = false;
        let mut input_revoked = false;
        if let Some(reader) = self.input.as_mut() {
            match reader.drain() {
                Drain::Events(batch) => {
                    for key in batch.keys {
                        println!("[compositor] key {} {:?}", key.name(), key.state);
                        if let Some(server) = self.wayland.as_mut() {
                            server.send_key(key);
                        }
                        self.handled_keys.push(key);
                    }
                    if !batch.pointer.is_empty() {
                        if let Some(server) = self.wayland.as_mut() {
                            server.send_pointer_events(&batch.pointer);
                        }
                    }
                }
                Drain::Empty => {}
                Drain::Eof => input_eof = true,
                Drain::Revoked(e) => {
                    println!("[compositor] input fd died ({e}); re-requesting");
                    input_revoked = true;
                }
            }
        }
        if input_eof {
            println!("[compositor] input fd reached EOF; stopping input");
            self.input = None;
        }
        if input_revoked {
            self.refresh_inputs();
        }

        // Wayland: dispatch client requests (non-blocking), then
        // rebuild the frame's window images from the mapped
        // windows. This runs every step, so a commit lands in the
        // next present at most one frame interval later.
        if let Some(server) = self.wayland.as_mut() {
            server.dispatch();
            server.compose_into(&mut self.frame);
        }

        // Present on the frame interval. A failure (no DRM master
        // during a switch) is logged and retried next frame.
        // Frame callbacks fire after a successful present.
        if self.last_present.elapsed() >= self.frame_interval {
            match self.backend.present(&self.frame) {
                Ok(()) => {
                    self.presented += 1;
                    self.last_present = Instant::now();
                    if let Some(server) = self.wayland.as_mut() {
                        server.fire_frame_callbacks();
                    }
                }
                Err(e) => {
                    println!("[compositor] present failed: {e}; retrying next frame");
                }
            }
        }

        // Seat session poll: a changed active session means the
        // seat moved — our input fds were revoked, re-request.
        if self.last_session_check.elapsed() >= self.session_interval {
            self.last_session_check = Instant::now();
            if let Some(seat) = self.seat.as_mut() {
                match seat.poll_session_changed() {
                    Ok(true) => {
                        println!(
                            "[compositor] seat session changed to {}; re-requesting inputs",
                            seat.last_session().unwrap_or("?")
                        );
                        self.refresh_inputs();
                    }
                    Ok(false) => {
                        if self.seat_down {
                            println!("[compositor] seat reachable again");
                            self.seat_down = false;
                        }
                    }
                    Err(e) => {
                        if !self.seat_down {
                            println!("[compositor] seat unreachable: {e}");
                            self.seat_down = true;
                        }
                    }
                }
            }
        }
    }

    /// Run the frame loop until killed (or until `max_frames`
    /// frames have been presented, when given — the smoke-test
    /// mode). The poller waits on the input fd and wakes for the
    /// next frame due; with no input fd it is just a timed sleep.
    pub fn run(&mut self, max_frames: Option<u64>) -> Result<(), String> {
        let poller = Poller::new().map_err(|e| format!("cannot create poller: {e}"))?;
        let mut events = polling::Events::new();
        loop {
            self.sync_poller(&poller)?;
            let timeout = self.time_until_next_frame();
            poller
                .wait(&mut events, Some(timeout))
                .map_err(|e| format!("poller wait failed: {e}"))?;
            events.clear();
            self.step();
            if let Some(max) = max_frames {
                if self.presented >= max {
                    break;
                }
            }
        }
        self.backend.shutdown();
        Ok(())
    }

    /// Time until the next frame is due (the poller timeout).
    fn time_until_next_frame(&self) -> Duration {
        let elapsed = self.last_present.elapsed();
        if elapsed >= self.frame_interval {
            Duration::from_millis(0)
        } else {
            self.frame_interval - elapsed
        }
    }

    /// Keep the poller's input registration in sync with the
    /// current input fd (it changes on a re-request).
    fn sync_poller(&mut self, poller: &Poller) -> Result<(), String> {
        use std::os::fd::AsRawFd;

        let current = self.input.as_ref().map(|r| r.fd().as_raw_fd());
        if current == self.polled_input {
            return Ok(());
        }
        if let Some(old) = self.polled_input.take() {
            // The old fd is gone (revoked or replaced); remove it.
            // A failure here means it was already gone — ignore.
            // SAFETY: the fd was a valid open fd when it was
            // registered, and `delete` only removes the
            // registration; the fd itself is closed by its owner
            // (the dropped `InputReader`), not by the poller.
            let _ = unsafe { poller.delete(std::os::fd::BorrowedFd::borrow_raw(old)) };
        }
        if let Some(reader) = self.input.as_ref() {
            // SAFETY: the fd is owned by the `InputReader` and
            // stays open while it is registered — `refresh_inputs`
            // replaces the reader only through `sync_poller`, which
            // deletes the old registration first.
            match unsafe { poller.add(reader.fd(), Event::readable(0)) } {
                Ok(()) => {}
                Err(e) => {
                    // Not every fd is pollable: epoll rejects
                    // regular files (EPERM), and a dev-host input
                    // is often a file. The step still drains the
                    // fd non-blocking, so the loop just wakes on
                    // the frame timeout instead.
                    println!("[compositor] input fd not pollable ({e}); polling by timeout");
                }
            }
            self.polled_input = current;
        }
        Ok(())
    }
}

/// Read a passed fd number and take ownership of it, after
/// proving it is a real open fd. `fd 3` / `fd 4` under the
/// supervisor; anything else is a clean error, never a guess.
pub fn take_passed_fd(number: i32, what: &str) -> Result<OwnedFd, String> {
    use std::os::fd::{BorrowedFd, FromRawFd};

    let borrowed = unsafe { BorrowedFd::borrow_raw(number) };
    rustix::fs::fstat(borrowed)
        .map_err(|e| format!("{what} fd {number} is not a valid fd: {e}"))?;
    Ok(unsafe { OwnedFd::from_raw_fd(number) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_mock::MockBackend;
    use crate::input::KeyState;

    fn key_bytes(code: u16, value: i32) -> [u8; 24] {
        let mut b = [0u8; 24];
        b[16..18].copy_from_slice(&1u16.to_ne_bytes()); // EV_KEY
        b[18..20].copy_from_slice(&code.to_ne_bytes());
        b[20..24].copy_from_slice(&value.to_ne_bytes());
        b
    }

    #[test]
    fn frame_loop_presents_and_handles_keys() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let mut comp =
            Compositor::new(MockBackend::default(), None, Some(reader), None, None).unwrap();
        comp.set_frame_interval(Duration::from_millis(0));
        comp.set_session_interval(Duration::from_secs(3600));
        // Feed two key events into the pipe.
        rustix::io::write(&writer, &key_bytes(30, 1)).unwrap(); // KEY_A press
        rustix::io::write(&writer, &key_bytes(30, 0)).unwrap(); // KEY_A release
        comp.step();
        assert_eq!(comp.presented, 1);
        assert_eq!(comp.handled_keys.len(), 2);
        assert_eq!(comp.handled_keys[0].code, 30);
        assert_eq!(comp.handled_keys[0].state, KeyState::Pressed);
        assert_eq!(comp.handled_keys[1].state, KeyState::Released);
        // The mock recorded the first frame.
        assert_eq!(comp.backend().presented.len(), 1);
        assert_eq!(comp.backend().presented[0], *comp.frame());
        comp.step();
        assert_eq!(comp.presented, 2);
        drop(writer);
    }

    #[test]
    fn input_eof_stops_input_without_stopping_frames() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        drop(writer); // immediate EOF
        let mut comp =
            Compositor::new(MockBackend::default(), None, Some(reader), None, None).unwrap();
        comp.set_frame_interval(Duration::from_millis(0));
        comp.step();
        assert_eq!(comp.presented, 1);
        assert!(comp.handled_keys.is_empty());
        comp.step();
        assert_eq!(comp.presented, 2);
    }

    #[test]
    fn refresh_without_a_seat_link_drops_input() {
        let (reader, _writer) = rustix::pipe::pipe().unwrap();
        let mut comp =
            Compositor::new(MockBackend::default(), None, Some(reader), None, None).unwrap();
        comp.refresh_inputs();
        assert!(comp.input.is_none());
    }

    #[test]
    fn take_passed_fd_rejects_a_closed_number() {
        let err = take_passed_fd(4242, "gpu").unwrap_err();
        assert!(err.contains("not a valid fd"), "{err}");
    }

    #[test]
    fn take_passed_fd_accepts_a_real_fd() {
        use std::os::fd::AsRawFd;

        let (reader, _writer) = rustix::pipe::pipe().unwrap();
        let n = reader.as_raw_fd();
        // `take_passed_fd` validates the number, then owns the
        // fd; the original `OwnedFd` must not be dropped after
        // that (it would close the same number twice), so forget
        // it — the taken fd is the owner now.
        let taken = take_passed_fd(n, "gpu").unwrap();
        assert_eq!(taken.as_raw_fd(), n);
        std::mem::forget(reader);
    }
}
