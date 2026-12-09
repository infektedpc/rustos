//! Shell integration test: the real `rust-shell` client against
//! the real compositor (mock backend) and a real supervisor +
//! control socket, all in-process on this host.
//!
//! Three threads: the test thread drives the compositor's
//! `step()` and feeds evdev keys into its input pipe; a
//! supervisor thread serves the initctl socket; the shell thread
//! runs `rust_shell::run`. The test asserts what a user would
//! see: the launcher window appears in the compositor's frame,
//! Down moves the selection (the blue row moves), Enter really
//! starts the service (the supervisor reports it running), Esc
//! quits the shell.
//!
//! Same serial-mutex pattern as `rust-init`'s tests: the
//! supervisor reaps children process-wide, so the tests in this
//! file run one at a time.

use std::os::fd::OwnedFd;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rust_compositor::{Compositor, MockBackend};
use rust_init::control::{ControlServer, CONTROL_LISTENER_KEY};
use rust_init::manifest::RestartPolicy;
use rust_init::supervisor::{ServiceConfig, Supervisor};
use rust_shell::{run, ShellEvent, ShellOptions, SupervisorClient};

static SERIAL: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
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

fn config(name: &str) -> ServiceConfig {
    ServiceConfig {
        name: name.to_string(),
        exec: "/bin/sleep".to_string(),
        args: vec!["60".to_string()],
        restart: RestartPolicy::Never,
        after: vec![],
        ready_socket: None,
        capabilities: vec![],
    }
}

/// A real supervisor + control server on a temp socket, in a
/// thread. Returns the socket path, a stop flag, and the join
/// handle.
fn run_supervisor(
    tag: &str,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let socket_path = format!("/tmp/rust-shell-it-{tag}-{}.sock", std::process::id());
    let path = socket_path.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut sup = Supervisor::new(vec![config("sleeper"), config("quiet")]);
        let mut control = ControlServer::bind(&path).unwrap();
        let poller = polling::Poller::new().unwrap();
        control.register(&poller).unwrap();
        let mut events = polling::Events::new();
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = poller.wait(&mut events, Some(Duration::from_millis(20)));
            for ev in events.iter() {
                if ev.key == CONTROL_LISTENER_KEY {
                    control.accept(&poller);
                } else if control.is_connection(ev.key) {
                    control.service(&poller, ev.key, &ev, &mut sup);
                }
            }
            events.clear();
            sup.pump();
        }
        sup.shutdown();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::path::Path::new(&socket_path).exists() {
        if Instant::now() > deadline {
            panic!("supervisor socket never appeared");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    (socket_path, stop, handle)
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

fn px_at(px: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y as usize) * (width as usize) + (x as usize)) * 4;
    [px[i], px[i + 1], px[i + 2], px[i + 3]]
}

fn last_frame_pixels(comp: &Compositor<MockBackend>) -> Option<Vec<u8>> {
    comp.backend()
        .presented
        .last()
        .map(|f| f.rasterize(1024, 768))
}

/// Step the compositor until `cond` holds or the timeout hits.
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

/// Wait for a shell event matching `pred`, stepping the
/// compositor meanwhile.
fn wait_event(
    comp: &mut Compositor<MockBackend>,
    rx: &Receiver<ShellEvent>,
    timeout: Duration,
    pred: impl Fn(&ShellEvent) -> bool,
) -> Option<ShellEvent> {
    let deadline = Instant::now() + timeout;
    loop {
        comp.step();
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(ev) => {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
        if Instant::now() > deadline {
            return None;
        }
    }
}

/// The launcher window is 640x400, centered on 1024x768 at
/// (192, 184). Row 0 is at window y 64..100, row 1 at 104..140.
const BLUE: [u8; 4] = [0x3E, 0x88, 0xFF, 0xFF];
const DARK: [u8; 4] = [0x2E, 0x2E, 0x2E, 0xFF];

#[test]
fn shell_window_shows_navigates_and_launches() {
    let _guard = lock();
    let tag = "launch";
    let (sup_socket, sup_stop, sup_handle) = run_supervisor(tag);
    let wl_socket = format!("/tmp/rust-shell-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);

    let (ev_tx, ev_rx) = channel::<ShellEvent>();
    let (done_tx, done_rx) = channel::<Result<(), String>>();
    let opts = ShellOptions {
        wayland_socket: wl_socket.clone(),
        supervisor_socket: sup_socket.clone(),
        manifest: None,
        width: 640,
        height: 400,
    };
    std::thread::spawn(move || {
        let r = run(opts, Some(ev_tx));
        let _ = done_tx.send(r);
    });

    // The window appears: row 0 (the selected row) is blue at
    // the window's center column.
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 184 + 64 + 18) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "launcher window never appeared in the frame");
    // The desktop chrome shows through outside the window.
    let px = last_frame_pixels(&comp).unwrap();
    assert_eq!(px_at(&px, 1024, 100, 700), DARK);

    // Keyboard focus must arrive before keys do anything.
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::Entered)
    })
    .expect("shell never got keyboard enter");

    // KEY_DOWN (evdev 108) press + release: selection moves to
    // row 1, and the blue row moves with it.
    rustix::io::write(&input_writer, &key_bytes(108, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(108, 0)).unwrap();
    let moved = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::SelectionChanged(1))
    });
    assert_eq!(
        moved,
        Some(ShellEvent::SelectionChanged(1)),
        "Down did not move the selection"
    );
    let repainted = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, 184 + 64 + 18) == DARK
                    && px_at(&px, 1024, 512, 184 + 104 + 18) == BLUE
            })
            .unwrap_or(false)
    });
    assert!(repainted, "the blue row did not move after Down");

    // KEY_ENTER (evdev 28): the selected service ("quiet", row
    // 1) really starts in the supervisor.
    rustix::io::write(&input_writer, &key_bytes(28, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(28, 0)).unwrap();
    let launched = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, ShellEvent::Launched { name, ok: true, .. } if name == "quiet"),
    );
    assert!(
        launched.is_some(),
        "Enter did not launch the selected service"
    );
    let client = SupervisorClient::new(&sup_socket);
    let services = client.status().expect("status after launch");
    let quiet = services.iter().find(|s| s.name == "quiet").unwrap();
    assert_eq!(
        quiet.state,
        rust_init::protocol::ServiceState::Running,
        "supervisor does not report the launched service running"
    );

    // KEY_ESC (evdev 1): the shell quits cleanly.
    rustix::io::write(&input_writer, &key_bytes(1, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(1, 0)).unwrap();
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::Quit)
    })
    .expect("shell never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shell thread never returned");
    assert!(done.is_ok(), "shell run failed: {done:?}");

    sup_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sup_handle.join().unwrap();
    let _ = std::fs::remove_file(&wl_socket);
    let _ = std::fs::remove_file(&sup_socket);
}

#[test]
fn shell_pointer_hover_click_leave_and_keyboard() {
    let _guard = lock();
    let tag = "pointer";
    let (sup_socket, sup_stop, sup_handle) = run_supervisor(tag);
    let wl_socket = format!("/tmp/rust-shell-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);

    let (ev_tx, ev_rx) = channel::<ShellEvent>();
    let (done_tx, done_rx) = channel::<Result<(), String>>();
    let opts = ShellOptions {
        wayland_socket: wl_socket.clone(),
        supervisor_socket: sup_socket.clone(),
        manifest: None,
        width: 640,
        height: 400,
    };
    std::thread::spawn(move || {
        let r = run(opts, Some(ev_tx));
        let _ = done_tx.send(r);
    });

    // The window appears: row 0 (the selected row) is blue.
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 184 + 64 + 18) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "launcher window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::Entered)
    })
    .expect("shell never got keyboard enter");

    // The pointer starts at the output center (512, 384) —
    // surface-local (320, 200), over no row — so no selection
    // change yet. Move it up 78 px to row 1's center
    // (global y 306, local y 122): hover selects row 1, and
    // the blue row moves with it.
    rustix::io::write(&input_writer, &event_bytes(2, 1, -78)).unwrap(); // REL_Y
    let moved = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::SelectionChanged(1))
    });
    assert_eq!(
        moved,
        Some(ShellEvent::SelectionChanged(1)),
        "hover did not move the selection"
    );
    let repainted = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, 184 + 64 + 18) == DARK
                    && px_at(&px, 1024, 512, 184 + 104 + 18) == BLUE
            })
            .unwrap_or(false)
    });
    assert!(repainted, "the blue row did not move after hover");

    // Left-button press + release on row 1: "quiet" really
    // starts in the supervisor, the same as Enter.
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap(); // BTN_LEFT
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    let launched = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, ShellEvent::Launched { name, ok: true, .. } if name == "quiet"),
    );
    assert!(
        launched.is_some(),
        "click did not launch the hovered service"
    );
    let client = SupervisorClient::new(&sup_socket);
    let services = client.status().expect("status after click launch");
    let quiet = services.iter().find(|s| s.name == "quiet").unwrap();
    assert_eq!(
        quiet.state,
        rust_init::protocol::ServiceState::Running,
        "supervisor does not report the clicked service running"
    );

    // Move the pointer 200 px up (global y 106, above the
    // window's top at 184): the hover clears.
    rustix::io::write(&input_writer, &event_bytes(2, 1, -200)).unwrap(); // REL_Y
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::PointerLeft)
    })
    .expect("shell never reported the pointer leaving");

    // Keyboard still works after the pointer: Down wraps the
    // selection from row 1 to row 0, then Esc quits.
    rustix::io::write(&input_writer, &key_bytes(108, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(108, 0)).unwrap();
    let moved = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::SelectionChanged(0))
    });
    assert_eq!(
        moved,
        Some(ShellEvent::SelectionChanged(0)),
        "keyboard Down did not work after the pointer"
    );
    rustix::io::write(&input_writer, &key_bytes(1, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(1, 0)).unwrap();
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::Quit)
    })
    .expect("shell never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shell thread never returned");
    assert!(done.is_ok(), "shell run failed: {done:?}");

    sup_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sup_handle.join().unwrap();
    let _ = std::fs::remove_file(&wl_socket);
    let _ = std::fs::remove_file(&sup_socket);
}

#[test]
fn shell_without_supervisor_or_manifest_shows_no_services() {
    let _guard = lock();
    let tag = "empty";
    let wl_socket = format!("/tmp/rust-shell-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);

    let (ev_tx, ev_rx) = channel::<ShellEvent>();
    let (done_tx, done_rx) = channel::<Result<(), String>>();
    let opts = ShellOptions {
        wayland_socket: wl_socket.clone(),
        supervisor_socket: "/tmp/rust-shell-it-no-supervisor.sock".to_string(),
        manifest: None,
        width: 640,
        height: 400,
    };
    std::thread::spawn(move || {
        let r = run(opts, Some(ev_tx));
        let _ = done_tx.send(r);
    });

    // The window still opens (empty list, "NO SERVICES" text),
    // and Enter with nothing to launch does not crash it.
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == DARK)
            .unwrap_or(false)
    });
    assert!(shown, "empty launcher window never appeared");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::Entered)
    })
    .expect("shell never got keyboard enter");
    rustix::io::write(&input_writer, &key_bytes(28, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(28, 0)).unwrap();
    // No Launched event: nothing to launch. Esc still quits.
    rustix::io::write(&input_writer, &key_bytes(1, 1)).unwrap();
    rustix::io::write(&input_writer, &key_bytes(1, 0)).unwrap();
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, ShellEvent::Quit)
    })
    .expect("shell never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("shell thread never returned");
    assert!(done.is_ok(), "shell run failed: {done:?}");
    let _ = std::fs::remove_file(&wl_socket);
}
