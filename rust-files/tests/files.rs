//! Files integration test: the real `rust-files` client
//! against the real compositor (mock backend), in-process on
//! this host.
//!
//! Two threads: the test thread drives the compositor's
//! `step()` and feeds evdev input into its pipe; the files
//! thread runs `rust_files::run` on a temp directory. The test
//! asserts what a user would see: the listing window appears
//! in the compositor's frame, Down moves the selection (the
//! blue row moves), Enter navigates into a subdirectory,
//! Backspace returns, a double-click opens, nav buttons and
//! Alt+arrows walk history, multi-select delete confirms
//! before removing, Ctrl+C/V copies a file into another
//! directory, F2 renames by typing, Ctrl+Shift+N creates a
//! folder, Esc cancels a rename without quitting, Esc quits.
//!
//! Same serial-mutex pattern as `rust-shell`'s tests, so the
//! tests in this file run one at a time.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rust_compositor::{Compositor, MockBackend};
use rust_files::{run, FilesEvent, FilesOptions};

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

/// Any evdev event: `ty` 1 = EV_KEY, 2 = EV_REL.
fn event_bytes(ty: u16, code: u16, value: i32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[16..18].copy_from_slice(&ty.to_ne_bytes());
    b[18..20].copy_from_slice(&code.to_ne_bytes());
    b[20..24].copy_from_slice(&value.to_ne_bytes());
    b
}

fn press(writer: &OwnedFd, code: u16) {
    rustix::io::write(writer, &key_bytes(code, 1)).unwrap();
    rustix::io::write(writer, &key_bytes(code, 0)).unwrap();
}

/// Hold Ctrl (and optionally Shift) while pressing `code`
/// (evdev KEY_LEFTCTRL 29, KEY_LEFTSHIFT 42).
fn chord(writer: &OwnedFd, shift: bool, code: u16) {
    rustix::io::write(writer, &key_bytes(29, 1)).unwrap();
    if shift {
        rustix::io::write(writer, &key_bytes(42, 1)).unwrap();
    }
    press(writer, code);
    if shift {
        rustix::io::write(writer, &key_bytes(42, 0)).unwrap();
    }
    rustix::io::write(writer, &key_bytes(29, 0)).unwrap();
}

/// The evdev code (and whether Shift is needed) that types
/// `c` on a US layout — the inverse of the client's
/// `key_char`, for the characters these tests type.
fn evdev_char(c: char) -> Option<(u16, bool)> {
    let code = match c.to_ascii_lowercase() {
        'q' => 16,
        'w' => 17,
        'e' => 18,
        'r' => 19,
        't' => 20,
        'y' => 21,
        'u' => 22,
        'i' => 23,
        'o' => 24,
        'p' => 25,
        'a' => 30,
        's' => 31,
        'd' => 32,
        'f' => 33,
        'g' => 34,
        'h' => 35,
        'j' => 36,
        'k' => 37,
        'l' => 38,
        'z' => 44,
        'x' => 45,
        'c' => 46,
        'v' => 47,
        'b' => 48,
        'n' => 49,
        'm' => 50,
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
        '.' => 52,
        '-' => 12,
        _ => return None,
    };
    Some((code, c.is_ascii_uppercase()))
}

/// Type `text` into the rename/new-folder prompt.
fn type_str(writer: &OwnedFd, text: &str) {
    for c in text.chars() {
        let (code, shift) = evdev_char(c).unwrap_or_else(|| panic!("no evdev code for {c:?}"));
        if shift {
            rustix::io::write(writer, &key_bytes(42, 1)).unwrap();
        }
        press(writer, code);
        if shift {
            rustix::io::write(writer, &key_bytes(42, 0)).unwrap();
        }
    }
}

/// A temp tree: `root/adir/inside.txt`, `root/bfile.txt`,
/// `root/zfile.txt`. Listing order (dirs first): adir,
/// bfile.txt, zfile.txt.
fn make_tree(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("rust-files-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("adir")).unwrap();
    std::fs::write(root.join("adir/inside.txt"), b"hello").unwrap();
    std::fs::write(root.join("bfile.txt"), b"hi").unwrap();
    std::fs::write(root.join("zfile.txt"), b"hey").unwrap();
    std::fs::canonicalize(&root).unwrap()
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

/// Wait for a files event matching `pred`, stepping the
/// compositor meanwhile.
fn wait_event(
    comp: &mut Compositor<MockBackend>,
    rx: &Receiver<FilesEvent>,
    timeout: Duration,
    pred: impl Fn(&FilesEvent) -> bool,
) -> Option<FilesEvent> {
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

/// The window is 640x400, centered on 1024x768 at (192, 184).
/// Row 0 is at window y 88..112 (fill), row 1 at 116..140.
const BLUE: [u8; 4] = [0x3E, 0x88, 0xFF, 0xFF];
const DARK: [u8; 4] = [0x2E, 0x2E, 0x2E, 0xFF];
const ROW0_Y: u32 = 184 + 88 + 12;
const ROW1_Y: u32 = 184 + 116 + 12;

fn spawn_files(
    wl_socket: &str,
    start_dir: PathBuf,
) -> (Receiver<FilesEvent>, Receiver<Result<(), String>>) {
    let (ev_tx, ev_rx) = channel::<FilesEvent>();
    let (done_tx, done_rx) = channel::<Result<(), String>>();
    let opts = FilesOptions {
        wayland_socket: wl_socket.to_string(),
        start_dir,
        width: 640,
        height: 400,
    };
    std::thread::spawn(move || {
        let r = run(opts, Some(ev_tx));
        let _ = done_tx.send(r);
    });
    (ev_rx, done_rx)
}

#[test]
fn files_window_navigates_by_keyboard() {
    let _guard = lock();
    let tag = "keys";
    let root = make_tree(tag);
    let wl_socket = format!("/tmp/rust-files-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = spawn_files(&wl_socket, root.clone());

    // The window appears: row 0 (adir, selected) is blue at
    // the window's center column.
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, ROW0_Y) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "file manager window never appeared in the frame");
    // The desktop chrome shows through outside the window.
    let px = last_frame_pixels(&comp).unwrap();
    assert_eq!(px_at(&px, 1024, 100, 700), DARK);

    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Entered)
    })
    .expect("files never got keyboard enter");

    // KEY_DOWN (evdev 108): selection moves to row 1
    // (bfile.txt), and the blue row moves with it.
    press(&input_writer, 108);
    let moved = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::SelectionChanged(1))
    });
    assert_eq!(
        moved,
        Some(FilesEvent::SelectionChanged(1)),
        "Down did not move the selection"
    );
    let repainted = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, ROW0_Y) == DARK && px_at(&px, 1024, 512, ROW1_Y) == BLUE
            })
            .unwrap_or(false)
    });
    assert!(repainted, "the blue row did not move after Down");

    // Enter on the file: info in the status line, no navigation.
    press(&input_writer, 28); // KEY_ENTER
    let info = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s.contains("bfile.txt")),
    );
    assert!(info.is_some(), "Enter on a file did not show its info");

    // KEY_UP (evdev 103) back to adir, Enter navigates in.
    press(&input_writer, 103);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::SelectionChanged(0))
    })
    .expect("Up did not move the selection back");
    press(&input_writer, 28);
    let adir = root.join("adir").display().to_string();
    let navigated = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == adir),
    );
    assert!(navigated.is_some(), "Enter did not navigate into adir");
    // Inside: inside.txt is the only entry, selected (row 0 blue).
    let inside_shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, ROW0_Y) == BLUE && px_at(&px, 1024, 512, ROW1_Y) == DARK
            })
            .unwrap_or(false)
    });
    assert!(inside_shown, "subdir listing never appeared");

    // KEY_BACKSPACE (evdev 14): back to the parent.
    press(&input_writer, 14);
    let root_s = root.display().to_string();
    let back = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == root_s),
    );
    assert!(back.is_some(), "Backspace did not return to the parent");

    // KEY_ESC (evdev 1): quits cleanly.
    press(&input_writer, 1);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Quit)
    })
    .expect("files never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("files thread never returned");
    assert!(done.is_ok(), "files run failed: {done:?}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn files_pointer_hover_and_double_click() {
    let _guard = lock();
    let tag = "pointer";
    let root = make_tree(tag);
    let wl_socket = format!("/tmp/rust-files-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = spawn_files(&wl_socket, root.clone());

    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, ROW0_Y) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "file manager window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Entered)
    })
    .expect("files never got keyboard enter");

    // The pointer starts at the output center (512, 384) —
    // surface-local (320, 200), over row 4's slot, past the
    // 3 entries, so no selection change. Move up 72 px to
    // row 1's center (global y 312, local y 128): hover
    // selects row 1 and the blue row moves.
    rustix::io::write(&input_writer, &event_bytes(2, 1, -72)).unwrap(); // REL_Y
    let moved = wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::SelectionChanged(1))
    });
    assert_eq!(
        moved,
        Some(FilesEvent::SelectionChanged(1)),
        "hover did not move the selection"
    );

    // Move up 28 px to row 0 (adir), then double-click:
    // two left presses in quick succession navigate in.
    rustix::io::write(&input_writer, &event_bytes(2, 1, -28)).unwrap(); // REL_Y
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::SelectionChanged(0))
    })
    .expect("hover did not move the selection to row 0");
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap(); // BTN_LEFT
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap();
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    let adir = root.join("adir").display().to_string();
    let navigated = wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == adir),
    );
    assert!(
        navigated.is_some(),
        "double-click did not navigate into adir"
    );

    // Move the pointer 200 px up, above the window: hover clears.
    rustix::io::write(&input_writer, &event_bytes(2, 1, -200)).unwrap(); // REL_Y
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::PointerLeft)
    })
    .expect("files never reported the pointer leaving");

    press(&input_writer, 1); // KEY_ESC
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Quit)
    })
    .expect("files never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("files thread never returned");
    assert!(done.is_ok(), "files run failed: {done:?}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn files_missing_start_dir_falls_back_and_quits() {
    let _guard = lock();
    let tag = "fallback";
    let wl_socket = format!("/tmp/rust-files-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = spawn_files(&wl_socket, PathBuf::from("/definitely/not/a/real/path"));

    // The window still opens (showing `/` with a status note),
    // and Esc quits cleanly.
    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, 384) == DARK || px_at(&px, 1024, 512, ROW0_Y) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "fallback window never appeared");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Entered)
    })
    .expect("files never got keyboard enter");
    press(&input_writer, 1); // KEY_ESC
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Quit)
    })
    .expect("files never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("files thread never returned");
    assert!(done.is_ok(), "files run failed: {done:?}");
    let _ = std::fs::remove_file(&wl_socket);
}

/// Count non-dark pixels in a horizontal band — "is there
/// text/a row here" without depending on exact glyph shapes.
fn band_ink(px: &[u8], y0: u32, y1: u32) -> usize {
    let mut n = 0;
    for y in y0..y1 {
        for x in 192..832 {
            if px_at(px, 1024, x, y) != DARK {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn files_nav_buttons_and_alt_arrows() {
    let _guard = lock();
    let tag = "navbtn";
    let root = make_tree(tag);
    let wl_socket = format!("/tmp/rust-files-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = spawn_files(&wl_socket, root.clone());
    let root_s = root.display().to_string();
    let adir = root.join("adir").display().to_string();

    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, ROW0_Y) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "file manager window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Entered)
    })
    .expect("files never got keyboard enter");

    // Enter navigates into adir (row 0 selected at start).
    press(&input_writer, 28); // KEY_ENTER
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == adir),
    )
    .expect("Enter did not navigate into adir");
    // Inside adir there is one entry: row 1's band is empty.
    let inside = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| band_ink(&px, ROW1_Y - 12, ROW1_Y + 12) == 0)
            .unwrap_or(false)
    });
    assert!(inside, "subdir listing never appeared");

    // Click the Back button. Window at (192,184); Back button
    // local center (34,24) -> global (226,208). The pointer
    // starts at the output center (512,384).
    rustix::io::write(&input_writer, &event_bytes(2, 0, -286)).unwrap(); // REL_X
    rustix::io::write(&input_writer, &event_bytes(2, 1, -176)).unwrap(); // REL_Y
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap(); // BTN_LEFT
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == root_s),
    )
    .expect("Back button did not return to the parent listing");
    // The listing changed in pixels: row 1 has text again,
    // and row 0 (adir, where we came from) is selected blue.
    let back_shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, ROW0_Y) == BLUE && band_ink(&px, ROW1_Y - 12, ROW1_Y + 12) > 0
            })
            .unwrap_or(false)
    });
    assert!(back_shown, "parent listing did not repaint after Back");

    // Alt+Right goes Forward into adir again (evdev
    // KEY_LEFTALT 56 held while KEY_RIGHT 106 presses).
    rustix::io::write(&input_writer, &key_bytes(56, 1)).unwrap();
    press(&input_writer, 106);
    rustix::io::write(&input_writer, &key_bytes(56, 0)).unwrap();
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == adir),
    )
    .expect("Alt+Right did not go forward into adir");

    // Alt+Left goes Back to root.
    rustix::io::write(&input_writer, &key_bytes(56, 1)).unwrap();
    press(&input_writer, 105); // KEY_LEFT
    rustix::io::write(&input_writer, &key_bytes(56, 0)).unwrap();
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == root_s),
    )
    .expect("Alt+Left did not go back to root");

    press(&input_writer, 1); // KEY_ESC
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Quit)
    })
    .expect("files never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("files thread never returned");
    assert!(done.is_ok(), "files run failed: {done:?}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn files_delete_cancel_then_confirm() {
    let _guard = lock();
    let tag = "delete";
    let root = make_tree(tag);
    let wl_socket = format!("/tmp/rust-files-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = spawn_files(&wl_socket, root.clone());

    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, ROW0_Y) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "file manager window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Entered)
    })
    .expect("files never got keyboard enter");

    // Check bfile.txt and zfile.txt: Down, Space, Down, Space
    // (evdev KEY_DOWN 108, KEY_SPACE 57).
    press(&input_writer, 108);
    press(&input_writer, 57);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::CheckedChanged(1))
    })
    .expect("Space did not check bfile.txt");
    press(&input_writer, 108);
    press(&input_writer, 57);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::CheckedChanged(2))
    })
    .expect("Space did not check zfile.txt");

    // Click the toolbar Delete button: local center (512,67)
    // -> global (704,251); pointer starts at (512,384).
    rustix::io::write(&input_writer, &event_bytes(2, 0, 192)).unwrap(); // REL_X
    rustix::io::write(&input_writer, &event_bytes(2, 1, -133)).unwrap(); // REL_Y
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap(); // BTN_LEFT
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::DeleteConfirmation(2))
    })
    .expect("Delete button did not open the confirmation");
    // Nothing deleted yet — confirmation is mandatory.
    assert!(root.join("bfile.txt").exists() && root.join("zfile.txt").exists());

    // Esc cancels (does not quit): nothing deleted, checks kept.
    press(&input_writer, 1); // KEY_ESC
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s.contains("CANCELLED")),
    )
    .expect("Esc did not cancel the deletion");
    assert!(root.join("bfile.txt").exists() && root.join("zfile.txt").exists());

    // Delete key (evdev 111) reopens; click the panel's
    // Delete button. Panel for 2 names: local (60,118)
    // 520x164; confirm button local center (509,248) ->
    // global (701,432). Pointer is at (704,251).
    press(&input_writer, 111); // KEY_DELETE
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::DeleteConfirmation(2))
    })
    .expect("Delete key did not reopen the confirmation");
    rustix::io::write(&input_writer, &event_bytes(2, 0, -3)).unwrap(); // REL_X
    rustix::io::write(&input_writer, &event_bytes(2, 1, 181)).unwrap(); // REL_Y
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 1)).unwrap(); // BTN_LEFT
    rustix::io::write(&input_writer, &event_bytes(1, 0x110, 0)).unwrap();
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s == "DELETED 2 ITEMS"),
    )
    .expect("confirm did not delete the checked files");
    // Gone from disk; adir and its contents remain.
    assert!(!root.join("bfile.txt").exists() && !root.join("zfile.txt").exists());
    assert!(root.join("adir/inside.txt").exists());
    // Gone from the listing in pixels: only adir remains, so
    // row 1's band is empty and row 0 is selected blue.
    let after = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| {
                px_at(&px, 1024, 512, ROW0_Y) == BLUE
                    && band_ink(&px, ROW1_Y - 12, ROW1_Y + 12) == 0
            })
            .unwrap_or(false)
    });
    assert!(after, "listing did not repaint after deletion");

    press(&input_writer, 1); // KEY_ESC
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Quit)
    })
    .expect("files never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("files thread never returned");
    assert!(done.is_ok(), "files run failed: {done:?}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&wl_socket);
}

#[test]
fn files_copy_paste_rename_new_folder() {
    let _guard = lock();
    let tag = "clipboard";
    let root = make_tree(tag);
    let wl_socket = format!("/tmp/rust-files-it-wl-{tag}-{}.sock", std::process::id());
    let (mut comp, input_writer) = make_compositor(&wl_socket);
    let (ev_rx, done_rx) = spawn_files(&wl_socket, root.clone());
    let adir = root.join("adir").display().to_string();

    let shown = step_until(&mut comp, Duration::from_secs(5), |c| {
        last_frame_pixels(c)
            .map(|px| px_at(&px, 1024, 512, ROW0_Y) == BLUE)
            .unwrap_or(false)
    });
    assert!(shown, "file manager window never appeared in the frame");
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Entered)
    })
    .expect("files never got keyboard enter");

    // Down to bfile.txt, Ctrl+C copies the cursor row
    // (evdev KEY_DOWN 108, KEY_C 46 with Ctrl held).
    press(&input_writer, 108);
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::SelectionChanged(1))
    })
    .expect("Down did not move the selection");
    chord(&input_writer, false, 46); // Ctrl+C
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::ClipboardChanged(1))
    })
    .expect("Ctrl+C did not copy");
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s.contains("COPIED")),
    )
    .expect("copy did not report in the status line");

    // Up to adir, Enter in, Ctrl+V pastes there. The
    // clipboard survived the navigation.
    press(&input_writer, 103); // KEY_UP
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::SelectionChanged(0))
    })
    .expect("Up did not move the selection back");
    press(&input_writer, 28); // KEY_ENTER
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::Navigated(p) if *p == adir),
    )
    .expect("Enter did not navigate into adir");
    chord(&input_writer, false, 47); // Ctrl+V
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s == "PASTED 1 ITEM: bfile.txt"),
    )
    .expect("Ctrl+V did not paste into adir");
    // On disk, with contents; the original is untouched.
    assert_eq!(std::fs::read(root.join("adir/bfile.txt")).unwrap(), b"hi");
    assert!(root.join("bfile.txt").exists());

    // F2 (evdev 60) renames the pasted file (selected after
    // paste): typing replaces the selected name, Enter
    // confirms.
    press(&input_writer, 60); // KEY_F2
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::EditOpened)
    })
    .expect("F2 did not open the rename prompt");
    type_str(&input_writer, "renamed");
    press(&input_writer, 28); // KEY_ENTER
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s == "RENAMED bfile.txt TO renamed"),
    )
    .expect("rename did not confirm");
    assert!(root.join("adir/renamed").exists());
    assert!(!root.join("adir/bfile.txt").exists());

    // Ctrl+Shift+N (evdev KEY_N 49) creates a folder by
    // typing its name into the prompt.
    chord(&input_writer, true, 49); // Ctrl+Shift+N
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::EditOpened)
    })
    .expect("Ctrl+Shift+N did not open the new-folder prompt");
    type_str(&input_writer, "newdir");
    press(&input_writer, 28); // KEY_ENTER
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s == "CREATED FOLDER newdir"),
    )
    .expect("new folder did not confirm");
    assert!(root.join("adir/newdir").is_dir());

    // F2 on the new folder (selected after creation), type
    // a different name, Esc cancels: the name is unchanged
    // and the app does not quit.
    press(&input_writer, 60); // KEY_F2
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::EditOpened)
    })
    .expect("F2 did not reopen the rename prompt");
    type_str(&input_writer, "oops");
    press(&input_writer, 1); // KEY_ESC cancels the edit
    wait_event(
        &mut comp,
        &ev_rx,
        Duration::from_secs(5),
        |e| matches!(e, FilesEvent::StatusChanged(s) if s == "RENAME CANCELLED"),
    )
    .expect("Esc did not cancel the rename");
    assert!(root.join("adir/newdir").is_dir());
    assert!(!root.join("adir/oops").exists());

    // Esc with no prompt open quits cleanly.
    press(&input_writer, 1); // KEY_ESC
    wait_event(&mut comp, &ev_rx, Duration::from_secs(5), |e| {
        matches!(e, FilesEvent::Quit)
    })
    .expect("files never quit on Esc");
    let done = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("files thread never returned");
    assert!(done.is_ok(), "files run failed: {done:?}");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&wl_socket);
}
