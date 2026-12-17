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
/// uppercase letters via Shift), with no Enter at the end.
fn type_str(writer: &OwnedFd, s: &str) {
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            rustix::io::write(writer, &key_bytes(42, 1)).unwrap(); // LShift
            key(writer, evdev_for(c.to_ascii_lowercase()).unwrap());
            rustix::io::write(writer, &key_bytes(42, 0)).unwrap();
        } else {
            key(writer, evdev_for(c).unwrap());
        }
    }
}

/// Type a string (lowercase letters, digits, space;
/// uppercase letters via Shift), then Enter.
fn type_line(writer: &OwnedFd, s: &str) {
    type_str(writer, s);
    key(writer, 28); // Enter
}

/// Ctrl-C: hold Left Ctrl, press C, release both.
fn ctrl_c(writer: &OwnedFd) {
    rustix::io::write(writer, &key_bytes(29, 1)).unwrap(); // LCtrl
    rustix::io::write(writer, &key_bytes(46, 1)).unwrap(); // C
    rustix::io::write(writer, &key_bytes(46, 0)).unwrap();
    rustix::io::write(writer, &key_bytes(29, 0)).unwrap();
}

/// Any evdev event: `ty` 2 = EV_REL, 3 = EV_ABS. (Same shape
/// as the shell tests' helper.)
fn event_bytes(ty: u16, code: u16, value: i32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[16..18].copy_from_slice(&ty.to_ne_bytes());
    b[18..20].copy_from_slice(&code.to_ne_bytes());
    b[20..24].copy_from_slice(&value.to_ne_bytes());
    b
}

/// Hold Left Shift, press PageUp (104) or PageDown (109)
/// once, release Shift.
fn shift_page(writer: &OwnedFd, code: u16) {
    rustix::io::write(writer, &key_bytes(42, 1)).unwrap(); // LShift
    key(writer, code);
    rustix::io::write(writer, &key_bytes(42, 0)).unwrap();
}

/// A wheel step: EV_REL REL_WHEEL (code 8). Positive is wheel
/// up (toward older output), negative is wheel down (toward
/// the live bottom) — the evdev convention. The compositor
/// negates it into the wl_pointer axis convention (positive
/// scrolling down) on the wire.
fn wheel(writer: &OwnedFd, steps: i32) {
    rustix::io::write(writer, &event_bytes(2, 8, steps)).unwrap();
}

/// A small pointer motion, so the compositor sets pointer
/// focus on the terminal window (focus is only set on motion).
fn pointer_motion(writer: &OwnedFd) {
    rustix::io::write(writer, &event_bytes(2, 1, -1)).unwrap(); // REL_Y
}

/// The scrollbar is the 4 px strip at the window's right
/// edge: global x 828..831, y 184..583. Track and thumb
/// colors, as RGBA in the compositor's frame.
const TRACK: [u8; 4] = [0x1E, 0x1E, 0x1E, 0xFF];
const THUMB: [u8; 4] = [0x3E, 0x88, 0xFF, 0xFF];

/// The scrollbar thumb is at the top of the bar (the view is
/// at the oldest lines).
fn thumb_at_top(px: &[u8]) -> bool {
    px_at(px, 1024, 830, 184) == THUMB && px_at(px, 1024, 830, 583) == TRACK
}

/// Search highlight colors in the compositor's frame (RGBA):
/// the current match is Pluto accent blue, other matches ext
/// purple.
const CURRENT_BLUE: [u8; 4] = [0x3E, 0x88, 0xFF, 0xFF];
const OTHER_PURPLE: [u8; 4] = [0xCF, 0x7D, 0xFF, 0xFF];

/// The scrollbar thumb is at the bottom of the bar (the view
/// is live).
fn thumb_at_bottom(px: &[u8]) -> bool {
    px_at(px, 1024, 830, 184) == TRACK && px_at(px, 1024, 830, 583) == THUMB
}

/// Row 0 reads "LINE1": 'L' at cell 0 (row 0 col 0 set),
/// '1' at cell 4 (row 0 col 1 clear — a '3' would be set),
/// and no sixth character at cell 5.
fn row0_is_line1(px: &[u8]) -> bool {
    let (x0, y0) = cell_px(0, 0, 0, 0);
    let (x4, _) = cell_px(4, 0, 1, 0);
    let (x5, _) = cell_px(5, 0, 1, 0);
    px_at(px, 1024, x0, y0) == WHITE
        && px_at(px, 1024, x4, y0) == DARK
        && px_at(px, 1024, x5, y0) == DARK
}

/// Row 0 reads "LINE34" (the live top row after 60 lines):
/// '3' at cell 4 has row 0 col 1 set, where '1' would not.
fn row0_is_line34(px: &[u8]) -> bool {
    let (x4, y0) = cell_px(4, 0, 1, 0);
    px_at(px, 1024, x4, y0) == WHITE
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

    // Lowercase 'h' glyph row 2 is 11110 (col 1 set):
    // pixel (194, 188) is white while "hello" is on row 0.
    // Lowercase 'w' glyph row 2 is 10001: the same pixel
    // is dark once "world" replaced it, while 'w' row 2
    // col 0 keeps (192, 188) white.
    let (hx, hy) = cell_px(0, 0, 1, 2);
    let hello = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, hx, hy) == WHITE)
            .unwrap_or(false)
    });
    assert!(hello, "\"hello\" never appeared");
    let cleared = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, hx, hy) == DARK && px_at(&px, 1024, 192, 188) == WHITE)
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
fn terminal_scrollback_shift_pageup_down_and_typing_exits() {
    let _guard = lock();
    let tag = "scroll";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    // 60 lines on a 28-row screen: 33 lines of scrollback,
    // the live screen holds lines 34..60 plus a blank row.
    let (ev_rx, done_rx) = start_terminal(
        &wl_socket,
        "/bin/sh",
        vec![
            "-c".to_string(),
            "for i in $(seq 1 60); do echo \"LINE$i\"; done; sleep 30".to_string(),
        ],
    );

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

    // Wait for the scrollback to exist: the scrollbar track
    // appears at the top of the bar (before that the pixel is
    // the terminal's dark background).
    let has_scrollback = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 830, 184) == TRACK)
            .unwrap_or(false)
    });
    assert!(has_scrollback, "scrollback never appeared");

    // Live bottom: the thumb is at the bottom of the bar.
    let live = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| thumb_at_bottom(&px))
            .unwrap_or(false)
    });
    assert!(live, "scrollbar thumb was not at the bottom");

    // Two Shift+PageUp presses (one screenful each) reach the
    // oldest lines: row 0 is "LINE1", the thumb is at the top.
    shift_page(&input_writer, 104); // PageUp
    shift_page(&input_writer, 104);
    let at_top = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| row0_is_line1(&px) && thumb_at_top(&px))
            .unwrap_or(false)
    });
    assert!(
        at_top,
        "Shift+PageUp did not reach the oldest lines (LINE1 / thumb at top)"
    );

    // Two Shift+PageDown presses return to the live bottom:
    // row 0 is "LINE34" again, the thumb is at the bottom.
    shift_page(&input_writer, 109); // PageDown
    shift_page(&input_writer, 109);
    let back = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| row0_is_line34(&px) && thumb_at_bottom(&px))
            .unwrap_or(false)
    });
    assert!(back, "Shift+PageDown did not return to the live bottom");

    // One Shift+PageUp, then a typed key: typing exits
    // scrollback mode and the view returns to the live bottom
    // (the 'x' goes to the pty — `sleep` is foreground, so
    // nothing echoes; the thumb position is the assertion).
    shift_page(&input_writer, 104);
    let up = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| !thumb_at_bottom(&px))
            .unwrap_or(false)
    });
    assert!(up, "Shift+PageUp did not leave the live bottom");
    key(&input_writer, 45); // 'x'
    let exited = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| thumb_at_bottom(&px))
            .unwrap_or(false)
    });
    assert!(exited, "typing did not exit scrollback mode");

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
fn terminal_scrollback_wheel_scrolls() {
    let _guard = lock();
    let tag = "wheel";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = start_terminal(
        &wl_socket,
        "/bin/sh",
        vec![
            "-c".to_string(),
            "for i in $(seq 1 60); do echo \"LINE$i\"; done; sleep 30".to_string(),
        ],
    );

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
    let has_scrollback = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 830, 184) == TRACK)
            .unwrap_or(false)
    });
    assert!(has_scrollback, "scrollback never appeared");

    // Pointer focus is only set on motion: move the pointer a
    // pixel (it starts over the terminal window), then wheel
    // up 12 steps — 36 lines, past the 33 lines of scrollback,
    // so the view lands at the oldest lines.
    pointer_motion(&input_writer);
    wheel(&input_writer, 12);
    let at_top = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| row0_is_line1(&px) && thumb_at_top(&px))
            .unwrap_or(false)
    });
    assert!(
        at_top,
        "wheel up did not reach the oldest lines (LINE1 / thumb at top)"
    );

    // Wheel down 12 steps returns to the live bottom.
    wheel(&input_writer, -12);
    let back = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| row0_is_line34(&px) && thumb_at_bottom(&px))
            .unwrap_or(false)
    });
    assert!(back, "wheel down did not return to the live bottom");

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
fn terminal_scrollback_search_finds_steps_and_cancels() {
    let _guard = lock();
    let tag = "search";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    // 60 lines on a 28-row screen: 33 lines of scrollback,
    // the live screen holds lines 34..60 plus a blank row.
    let (ev_rx, done_rx) = start_terminal(
        &wl_socket,
        "/bin/sh",
        vec![
            "-c".to_string(),
            "for i in $(seq 1 60); do echo \"LINE$i\"; done; sleep 30".to_string(),
        ],
    );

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
    let has_scrollback = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 830, 184) == TRACK)
            .unwrap_or(false)
    });
    assert!(has_scrollback, "scrollback never appeared");

    // `/` opens the search: the prompt row (row 27) shows
    // '/', and the live cursor is hidden — cell (0,27)'s
    // glyph-col-0 pixel is dark (a shown cursor would make
    // the whole cell white).
    key(&input_writer, 53); // '/'
    let prompt = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 192, 562) == DARK)
            .unwrap_or(false)
    });
    assert!(
        prompt,
        "search prompt did not appear (or the cursor stayed visible)"
    );

    // Type "line5" (case-insensitive: the lines are LINE5,
    // LINE50..59): 11 matches. The search starts from the
    // live view top (LINE34), so the first match at or after
    // it is LINE50 — the 2nd match — and the view jumps to
    // it: LINE50 lands on view row 16, LINE51 on row 17.
    type_str(&input_writer, "line5");
    let found = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                // Current match (row 16) is blue, the next
                // match (row 17) purple; the 'L' glyph's col
                // 1 is a gap pixel in both cells.
                px_at(&px, 1024, 194, 408) == CURRENT_BLUE
                    && px_at(&px, 1024, 194, 422) == OTHER_PURPLE
                    // Status "2 of 11": '2' at prompt cell 8
                    // (glyph row 0 col 1 set), the second '1'
                    // at cell 13 (glyph row 0 col 2 set).
                    && px_at(&px, 1024, 290, 562) == WHITE
                    && px_at(&px, 1024, 352, 562) == WHITE
            })
            .unwrap_or(false)
    });
    assert!(
        found,
        "\"line5\" search did not land on LINE50 (blue) / LINE51 (purple) with status 2 of 11"
    );

    // Enter steps to the next match, LINE51: the blue moves
    // down one row and the status becomes "3 of 11" ('3'
    // glyph row 0 col 0 set at prompt cell 8).
    key(&input_writer, 28); // Enter
    let stepped = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 194, 408) == OTHER_PURPLE
                    && px_at(&px, 1024, 194, 422) == CURRENT_BLUE
                    && px_at(&px, 1024, 288, 562) == WHITE
            })
            .unwrap_or(false)
    });
    assert!(stepped, "Enter did not step the search to LINE51");

    // Esc cancels the search and returns to the live bottom:
    // the thumb is at the bottom, the prompt is gone (the
    // status '2' pixel at prompt cell 8 is dark again), and
    // the live cursor is back (cell (0,27) is white).
    key(&input_writer, 1); // Esc
    let cancelled = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                thumb_at_bottom(&px)
                    && px_at(&px, 1024, 290, 562) == DARK
                    && px_at(&px, 1024, 192, 562) == WHITE
            })
            .unwrap_or(false)
    });
    assert!(
        cancelled,
        "Esc did not cancel the search back to the live bottom"
    );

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
fn terminal_scrollback_search_no_match() {
    let _guard = lock();
    let tag = "nomatch";
    let wl_socket = format!("/tmp/rust-terminal-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = start_terminal(
        &wl_socket,
        "/bin/sh",
        vec![
            "-c".to_string(),
            "for i in $(seq 1 60); do echo \"LINE$i\"; done; sleep 30".to_string(),
        ],
    );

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
    let has_scrollback = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 830, 184) == TRACK)
            .unwrap_or(false)
    });
    assert!(has_scrollback, "scrollback never appeared");

    // `/zzz`: no line contains it. The prompt shows
    // "/zzz  no match" — 'n' at prompt cell 6, glyph row 2
    // col 0 set (lowercase 'n' is x-height) — and the view
    // stays at the live bottom (the thumb never leaves the
    // bottom of the bar).
    key(&input_writer, 53); // '/'
    type_str(&input_writer, "zzz");
    let no_match = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 264, 566) == WHITE && thumb_at_bottom(&px))
            .unwrap_or(false)
    });
    assert!(
        no_match,
        "\"zzz\" search did not show \"no match\" at the live bottom"
    );

    // Enter with no matches does nothing (the view stays
    // live), and Esc cancels back to the plain live bottom
    // (the 'n' pixel goes dark with the prompt).
    key(&input_writer, 28); // Enter
    step_for(&mut comp, Duration::from_millis(300));
    let still_live = last_frame_pixels(&comp)
        .map(|px| thumb_at_bottom(&px))
        .unwrap_or(false);
    assert!(still_live, "Enter with no matches moved the view");
    key(&input_writer, 1); // Esc
    let cancelled = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 264, 566) == DARK)
            .unwrap_or(false)
    });
    assert!(cancelled, "Esc did not clear the \"no match\" prompt");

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
