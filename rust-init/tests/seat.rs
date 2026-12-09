//! Seat daemon proof on this host: run the real `rust-seat`
//! binary with stand-in devices (`/dev/null` as the GPU, a temp
//! file as an input node — this VM has no GPU), and prove a client
//! really receives a working fd over SCM_RIGHTS.
//!
//! Each test runs its own daemon on its own socket path, so tests
//! in this file do not interfere with each other.

use rust_init::seat::{request_device_fd, DEFAULT_GPU_PATH};
use rustix::process::{kill_process, Pid, Signal};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A unique temp path for this test process.
fn unique_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "rust-init-seat-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

/// Wait for the daemon's socket file to appear (bind + listen happen
/// before the accept loop, so the socket is usable once it exists).
fn wait_for_socket(path: &std::path::Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() > deadline {
            panic!("seat socket {path:?} did not appear within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn spawn_seat(socket: &std::path::Path, gpu: &str, inputs: &[std::path::PathBuf]) -> Child {
    let bin = env!("CARGO_BIN_EXE_rust-seat");
    let mut cmd = Command::new(bin);
    cmd.arg("--socket").arg(socket).arg("--gpu").arg(gpu);
    for input in inputs {
        cmd.arg("--input").arg(input);
    }
    cmd.stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("rust-seat binary runs")
}

/// SIGTERM the daemon and wait for a clean exit 0 (it drops DRM
/// master, revokes inputs, unlinks the socket, then exits).
fn stop_cleanly(mut child: Child) {
    kill_process(
        Pid::from_raw(child.id() as i32).expect("daemon pid is non-zero"),
        Signal::Term,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(
                    status.success(),
                    "rust-seat should exit 0 on SIGTERM, got {status}"
                );
                return;
            }
            Ok(None) => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("rust-seat did not exit after SIGTERM");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }
}

/// Read a received fd to the end (proves it is live) and return the
/// bytes.
fn read_fd(fd: std::os::unix::io::OwnedFd) -> Vec<u8> {
    let mut file = std::fs::File::from(fd);
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).unwrap();
    buf
}

#[test]
fn seat_serves_fds_to_clients() {
    let socket = unique_path("sock");
    let input = unique_path("input");
    std::fs::write(&input, "input-bytes\n").unwrap();
    let daemon = spawn_seat(&socket, "/dev/null", std::slice::from_ref(&input));
    wait_for_socket(&socket, Duration::from_secs(5));

    // The GPU stand-in is /dev/null: the received fd reads EOF at
    // once — proof it is the actual device, not a dead fd.
    let gpu_fd =
        request_device_fd(socket.to_str().unwrap(), "gpu").expect("gpu request should succeed");
    assert_eq!(read_fd(gpu_fd), Vec::<u8>::new());

    // The input stand-in is a temp file with known content: the
    // received fd must yield exactly that content.
    let input_fd = request_device_fd(socket.to_str().unwrap(), "input0")
        .expect("input0 request should succeed");
    assert_eq!(read_fd(input_fd), b"input-bytes\n");

    // An unknown device is an error, not a hang and not a crash —
    // and the daemon keeps serving afterwards.
    let err = request_device_fd(socket.to_str().unwrap(), "nope").unwrap_err();
    assert!(
        err.contains("unknown device"),
        "error must name the problem: {err}"
    );
    let again = request_device_fd(socket.to_str().unwrap(), "gpu")
        .expect("daemon must keep serving after a bad request");
    assert_eq!(read_fd(again), Vec::<u8>::new());

    // The `seat-request` client binary agrees.
    let out = Command::new(env!("CARGO_BIN_EXE_seat-request"))
        .arg("--socket")
        .arg(&socket)
        .arg("gpu")
        .output()
        .expect("seat-request runs");
    assert!(out.status.success(), "seat-request should exit 0");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("received fd") && text.contains("gpu"),
        "seat-request output: {text}"
    );

    stop_cleanly(daemon);
    assert!(!socket.exists(), "clean shutdown unlinks the socket");
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&socket);
}

#[test]
fn seat_starts_without_gpu_and_serves_what_it_has() {
    let socket = unique_path("sock");
    let input = unique_path("input");
    std::fs::write(&input, "still-here\n").unwrap();
    // The GPU node does not exist: the daemon must still start and
    // still serve the input node (graceful degradation).
    let daemon = spawn_seat(
        &socket,
        "/nonexistent/rust-init-test-gpu",
        std::slice::from_ref(&input),
    );
    wait_for_socket(&socket, Duration::from_secs(5));

    let err = request_device_fd(socket.to_str().unwrap(), "gpu").unwrap_err();
    assert!(
        err.contains("unavailable"),
        "missing gpu must be reported unavailable: {err}"
    );
    let input_fd = request_device_fd(socket.to_str().unwrap(), "input0")
        .expect("input0 must still work without a gpu");
    assert_eq!(read_fd(input_fd), b"still-here\n");

    stop_cleanly(daemon);
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&socket);
}

#[test]
fn seat_defaults_are_the_spec_paths() {
    // The defaults in the library are the spec's paths; the binary
    // prints them in --help, which is how a user finds them.
    assert_eq!(rust_init::seat::DEFAULT_SEAT_SOCKET_PATH, "/run/seat.sock");
    assert_eq!(DEFAULT_GPU_PATH, "/dev/dri/card0");
}
