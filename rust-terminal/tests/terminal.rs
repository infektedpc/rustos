//! Terminal integration test: the real `rust-terminal` client
//! against the real compositor (mock backend) and a real pty,
//! all in-process on this host.
//!
//! Two threads: the test thread drives the compositor's
//! `step()` and feeds evdev keys into its input pipe; the
//! terminal thread runs `rust_terminal::run`. The test asserts
//! what a user would see: the pty's output appears in the
//! compositor's frame, typed keys reach the pty (a `cat`
//! echoes them back), `ESC[2J` clears the screen, the initial
//! winsize is what `stty` reports, and Ctrl-C interrupts a
//! foreground `sleep` while the shell survives.
//!
//! Same serial-mutex pattern as `rust-shell`'s tests: the
//! tests in this file run one at a time (pty children + the
//! compositor's frame loop are timing-sensitive under parallel
//! load).

use std::os::fd::OwnedFd;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rust_compositor::{Compositor, MockBackend};
use rust_terminal::{run, TerminalEvent, TerminalOptions};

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

/// One key press + release.
fn key(writer: &OwnedFd, code: u16) {
    rustix::io::write(writer, &key_bytes(code, 1)).unwrap();
    rustix::io::write(writer, &key_bytes(code, 0)).unwrap();
}

/// evdev code for a lowercase letter / digit / space.
fn evdev_for(c: char) -> Option<u16> {
    Some(match c {
        'a' => 30,
        'b' => 48,
        'c' => 46,
        'd' => 32,
        'e' => 18,
        'f' => 33,
        'g' => 34,
        'h' => 35,
        'i' => 23,
        'j' => 36,
        'k' => 37,
        'l' => 38,
        'm' => 50,
        'n' => 49,
        'o' => 24,
        'p' => 25,
        'q' => 16,
        'r' => 19,
        's' => 31,
        't' => 20,
        'u' => 22,
        'v' => 47,
        'w' => 17,
        'x' => 45,
        'y' => 21,
        'z' => 44,
        '1' => 2,
        '2' => 3,
        '3' => 4,
        '4' => 5,
        '5' => 6,
        '6' => 7,
        '7' => 8,
        '8' => 9,
        '9' => 10,
        '0' => 11,
        ' ' => 57,
        _ => return None,
    })
}

/// Type a string (lowercase letters, digits, space;
/// uppercase letters via Shift), then Enter.
fn type_line(writer: &OwnedFd, s: &str) {
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            rustix::io::write(writer, &key_bytes(42, 1)).unwrap(); // LShift
            key(writer, evdev_for(c.to_ascii_lowercase()).unwrap());
            rustix::io::write(writer, &key_bytes(42, 0)).unwrap();
        } else {
            key(writer, evdev_for(c).unwrap());
        }
    }
    key(writer, 28); // Enter
}

/// Ctrl-C: hold Left Ctrl, press C, release both.
fn ctrl_c(writer: &OwnedFd) {
    rustix::io::write(writer, &key_bytes(29, 1)).unwrap(); // LCtrl
    rustix::io::write(writer, &key_bytes(46, 1)).unwrap(); // C
    rustix::io::write(writer, &key_bytes(46, 0)).unwrap();
    rustix::io::write(writer, &key_bytes(29, 0)).unwrap();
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

/// Step the compositor for `duration` (real time), so keys
/// and pty output keep flowing while the test waits.
fn step_for(comp: &mut Compositor<MockBackend>, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        comp.step();
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Wait for a terminal event matching `pred`, stepping the
/// compositor meanwhile.
fn wait_event(
    comp: &mut Compositor<MockBackend>,
    rx: &Receiver<TerminalEvent>,
    timeout: Duration,
    pred: impl Fn(&TerminalEvent) -> bool,
) -> Option<TerminalEvent> {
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

/// Start a terminal thread against `comp`'s socket. Returns
/// the event receiver and the done receiver.
fn start_terminal(
    wl_socket: &str,
    program: &str,
    args: Vec<String>,
) -> (Receiver<TerminalEvent>, Receiver<Result<(), String>>) {
    let (ev_tx, ev_rx) = channel::<TerminalEvent>();
    let (done_tx, done_rx) = channel::<Result<(), String>>();
    let opts = TerminalOptions {
        wayland_socket: wl_socket.to_string(),
        program: program.to_string(),
        args,
        width: 640,
        height: 400,
    };
    std::thread::spawn(move || {
        let r = run(opts, Some(ev_tx));
        let _ = done_tx.send(r);
    });
    (ev_rx, done_rx)
}

/// The terminal window is 640x400, centered on 1024x768 at
/// (192, 184). One cell is 12x14 px, so cell (cx, cy) starts
/// at (192 + cx*12, 184 + cy*14).
const WHITE: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
const DARK: [u8; 4] = [0x2E, 0x2E, 0x2E, 0xFF];

/// Pixel (x, y) of cell (`cx`, `cy`)'s glyph row `row`,
/// column `col` (both in glyph units, scaled by 2).
fn cell_px(cx: u32, cy: u32, col: u32, row: u32) -> (u32, u32) {
    (192 + cx * 12 + col * 2, 184 + cy * 14 + row * 2)
}

#[test]
fn terminal_cat_echoes_typing() {
    let _guard = lock();
    let tag = "cat";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = start_terminal(&wl_socket, "/bin/cat", vec![]);

    // The window appears: the cursor block (inverted cell at
    // 0,0) is white at the window's origin.
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 192, 184) == WHITE)
            .unwrap_or(false)
    });
    assert!(shown, "terminal window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, TerminalEvent::Entered)
    })
    .expect("terminal never got keyboard enter");

    // Type "hi" + Enter: the line discipline echoes "hi" on
    // row 0, and `cat` writes it back on row 1.
    type_line(&input_writer, "hi");
    let echoed = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                // 'h' glyph row 0 is 10001: col 0 set, at cell
                // (0,0) and at cell (0,1) after cat's echo.
                let (x0, y0) = cell_px(0, 0, 0, 0);
                let (x1, y1) = cell_px(0, 1, 0, 0);
                px_at(&px, 1024, x0, y0) == WHITE && px_at(&px, 1024, x1, y1) == WHITE
            })
            .unwrap_or(false)
    });
    assert!(echoed, "typed text never appeared in the frame");

    // Ctrl-C kills `cat`: the child exits and the terminal
    // quits cleanly.
    ctrl_c(&input_writer);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, TerminalEvent::ChildExited)
    })
    .expect("terminal never reported the child exiting");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal thread never returned");
    assert!(done.is_ok(), "terminal run failed: {done:?}");
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn terminal_ctrl_c_interrupts_sleep_and_shell_answers() {
    let _guard = lock();
    let tag = "sleep";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = start_terminal(&wl_socket, "/bin/sh", vec![]);

    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                // The cursor block is white: at (0,0) before the
                // shell prints its "$ " prompt, at (2,0) after
                // it. Either one proves the window is up.
                px_at(&px, 1024, 192, 184) == WHITE || px_at(&px, 1024, 216, 184) == WHITE
            })
            .unwrap_or(false)
    });
    assert!(shown, "terminal window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, TerminalEvent::Entered)
    })
    .expect("terminal never got keyboard enter");

    // Run a 60 s sleep, then Ctrl-C it. Step the compositor
    // for half a second first, so the shell has actually
    // forked the sleep before the interrupt arrives (a bare
    // thread sleep would not step the compositor, and the
    // queued Ctrl-C could land before the sleep starts).
    type_line(&input_writer, "sleep 60");
    step_for(&mut comp, Duration::from_millis(500));
    ctrl_c(&input_writer);
    // The shell survived: "echo DONE" prints DONE. Where it
    // lands is timing-dependent — the shell's post-interrupt
    // newline and the Enter echo interleave differently run to
    // run, so DONE can start at column 0 (the Enter echo moved
    // the cursor past the prompt) or at column 2 (right after
    // the "# " prompt). Scan rows 1..=6 at both columns. The
    // signature is the four row-0 pixels of D, O, N, E: D col
    // 0, O col 1, N col 0, E col 0. The typed line's echo has
    // its DONE at column 7 ("echo " first), so it never
    // matches; a prompt '#' at (0,r) has its col 0 dark.
    type_line(&input_writer, "echo DONE");
    let answered = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                (1..=6u32).any(|r| {
                    [0u32, 2].iter().any(|&col| {
                        let y = 184 + r * 14;
                        let x = 192 + col * 12;
                        px_at(&px, 1024, x, y) == WHITE
                            && px_at(&px, 1024, x + 14, y) == WHITE
                            && px_at(&px, 1024, x + 24, y) == WHITE
                            && px_at(&px, 1024, x + 36, y) == WHITE
                    })
                })
            })
            .unwrap_or(false)
    });
    assert!(
        answered,
        "shell did not answer after Ctrl-C (sleep not interrupted)"
    );

    // `exit` quits the shell, and the terminal with it.
    type_line(&input_writer, "exit");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, TerminalEvent::ChildExited)
    })
    .expect("terminal never reported the child exiting");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal thread never returned");
    assert!(done.is_ok(), "terminal run failed: {done:?}");
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn terminal_clear_screen() {
    let _guard = lock();
    let tag = "clear";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    // Print "hello", wait three seconds (long enough that
    // the window is up before the clear), clear the screen,
    // print "world", then sleep so the terminal stays open.
    let (ev_rx, done_rx) = start_terminal(
        &wl_socket,
        "/bin/sh",
        vec![
            "-c".to_string(),
            "printf \"hello\"; sleep 3; printf \"\\033[2Jworld\"; sleep 30".to_string(),
        ],
    );

    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 192, 184) == WHITE)
            .unwrap_or(false)
    });
    assert!(shown, "terminal window never appeared in the frame");

    // 'h' glyph row 3 is 11111 (all set): pixel (194, 190)
    // is white while "hello" is on row 0. 'w' glyph row 3 is
    // 10101: the same pixel is dark once "world" replaced it,
    // while 'w' row 0 col 0 keeps (192, 184) white.
    let (hx, hy) = cell_px(0, 0, 1, 3);
    let hello = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, hx, hy) == WHITE)
            .unwrap_or(false)
    });
    assert!(hello, "\"hello\" never appeared");
    let cleared = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, hx, hy) == DARK && px_at(&px, 1024, 192, 184) == WHITE)
            .unwrap_or(false)
    });
    assert!(cleared, "ESC[2J did not clear the screen");

    // Ctrl-C kills the trailing sleep; the shell exits and the
    // terminal quits.
    ctrl_c(&input_writer);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, TerminalEvent::ChildExited)
    })
    .expect("terminal never reported the child exiting");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal thread never returned");
    assert!(done.is_ok(), "terminal run failed: {done:?}");
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn terminal_initial_winsize_is_what_stty_reports() {
    let _guard = lock();
    let tag = "winsize";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    // A 640x400 window is 53x28 cells; `stty size` prints
    // "28 53" on row 0.
    let (ev_rx, done_rx) = start_terminal(
        &wl_socket,
        "/bin/sh",
        vec!["-c".to_string(), "stty size; sleep 30".to_string()],
    );

    // '2' glyph row 0 is 01110: col 1 set at cell (0,0).
    // '8' glyph row 0 is 01110 too: col 1 set at cell (1,0).
    let (x0, y0) = cell_px(0, 0, 1, 0);
    let (x1, y1) = cell_px(1, 0, 1, 0);
    let sized = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, x0, y0) == WHITE && px_at(&px, 1024, x1, y1) == WHITE)
            .unwrap_or(false)
    });
    assert!(sized, "\"28 53\" never appeared (wrong initial winsize?)");

    ctrl_c(&input_writer);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, TerminalEvent::ChildExited)
    })
    .expect("terminal never reported the child exiting");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal thread never returned");
    assert!(done.is_ok(), "terminal run failed: {done:?}");
    let _ = std::fs::remove_file(&wl_socket);
}
