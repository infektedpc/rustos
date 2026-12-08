//! End-to-end proof of initctl: run the real `rust-init` binary
//! with a real socket, then drive it with the real `initctl`
//! binary — start, stop, restart, status — plus malformed input
//! that must earn an error reply without killing the server.
//!
//! The binary is single-threaded, so — unlike a test-harness
//! process — no other thread can steal its SIGCHLD.

use rust_init::control::read_reply_frame;
use rust_init::protocol::{
    encode_frame, RequestMsg, Response, MAX_MESSAGE_BYTES, PROTOCOL_VERSION,
};
use rustix::process::{kill_process, Pid, Signal};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const MANIFEST: &str = r#"
[[service]]
name = "sleeper"
exec = "/bin/sleep"
args = ["60"]
restart = "Always"
"#;

/// Read the binary's stdout lines into a channel on a thread.
fn spawn_line_reader(child: &mut Child) -> Receiver<String> {
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    rx
}

/// Wait for a stdout line matching `want`, up to `timeout`.
fn wait_for_line(rx: &Receiver<String>, want: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                if line.contains(want) {
                    return;
                }
            }
            Err(_) => panic!("timed out waiting for stdout line containing {want:?}"),
        }
    }
}

/// Run the real `initctl` binary with the given arguments.
fn initctl(socket: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_initctl"))
        .arg("--socket")
        .arg(socket)
        .args(args)
        .output()
        .expect("initctl binary runs")
}

/// Parse the pid out of a `sleeper ... pid=N ...` status line.
fn parse_status_pid(line: &str) -> u32 {
    let marker = "pid=";
    let start = line.find(marker).expect("status line has a pid") + marker.len();
    let end = line[start..]
        .find(' ')
        .map(|i| i + start)
        .unwrap_or(line.len());
    line[start..end].parse().expect("pid is a number")
}

/// The `sleeper ...` line of a status output.
fn sleeper_line(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find(|l| l.starts_with("sleeper "))
        .expect("status lists the sleeper service")
        .to_string()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "initctl should exit 0, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn initctl_drives_the_real_server() {
    let dir = std::env::temp_dir().join(format!("rust-init-ctl-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let manifest_path = dir.join("services.toml");
    let socket_path = dir.join("initctl.sock");
    std::fs::write(&manifest_path, MANIFEST).unwrap();

    let bin = env!("CARGO_BIN_EXE_rust-init");
    let mut child = Command::new(bin)
        .arg("--manifest")
        .arg(&manifest_path)
        .arg("--no-mount")
        .arg("--socket")
        .arg(&socket_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("rust-init binary runs");
    let rx = spawn_line_reader(&mut child);
    wait_for_line(&rx, "initctl socket:", Duration::from_secs(5));
    wait_for_line(&rx, "sleeper started (PID ", Duration::from_secs(5));

    // status sees the service running.
    let out = initctl(&socket_path, &["status"]);
    assert_success(&out);
    let line = sleeper_line(&out);
    assert!(line.contains("running"), "expected running, got: {line}");
    let first_pid = parse_status_pid(&line);
    assert!(line.contains("restarts=0"), "got: {line}");

    // stop: the service dies and stays down (Always must not restart it).
    let out = initctl(&socket_path, &["stop", "sleeper"]);
    assert_success(&out);
    std::thread::sleep(Duration::from_millis(200));
    let out = initctl(&socket_path, &["status"]);
    let line = sleeper_line(&out);
    assert!(line.contains("stopped"), "expected stopped, got: {line}");
    assert!(line.contains("pid=-"), "got: {line}");

    // start: it comes back under a new pid.
    let out = initctl(&socket_path, &["start", "sleeper"]);
    assert_success(&out);
    let out = initctl(&socket_path, &["status"]);
    let line = sleeper_line(&out);
    assert!(line.contains("running"), "got: {line}");
    let second_pid = parse_status_pid(&line);
    assert_ne!(first_pid, second_pid, "restarted service needs a new pid");
    assert!(line.contains("restarts=1"), "got: {line}");

    // restart: the pid changes again.
    let out = initctl(&socket_path, &["restart", "sleeper"]);
    assert_success(&out);
    let out = initctl(&socket_path, &["status"]);
    let line = sleeper_line(&out);
    let third_pid = parse_status_pid(&line);
    assert_ne!(second_pid, third_pid, "restart must change the pid");

    // Unknown service: non-zero exit, server's error on stderr.
    let out = initctl(&socket_path, &["stop", "nope"]);
    assert!(!out.status.success(), "unknown service must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown service 'nope'"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Malformed bytes: a frame whose payload is not postcard earns
    // an Err reply — and the server stays alive afterwards.
    let mut stream = UnixStream::connect(&socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let garbage = b"xxxxx";
    let mut frame = (garbage.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(garbage);
    stream.write_all(&frame).unwrap();
    match read_reply_frame(&mut stream).unwrap().result {
        Response::Err { message } => assert!(
            message.contains("invalid request"),
            "expected invalid-request error, got: {message}"
        ),
        other => panic!("malformed bytes should earn Err, got {other:?}"),
    }

    // An absurd frame length earns an Err reply too.
    let mut stream = UnixStream::connect(&socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(&((MAX_MESSAGE_BYTES + 1) as u32).to_le_bytes())
        .unwrap();
    match read_reply_frame(&mut stream).unwrap().result {
        Response::Err { message } => assert!(
            message.contains("exceeds maximum"),
            "expected oversize error, got: {message}"
        ),
        other => panic!("oversize frame should earn Err, got {other:?}"),
    }

    // A request with a wrong protocol version earns an Err reply.
    let mut stream = UnixStream::connect(&socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let bad_version = RequestMsg {
        version: PROTOCOL_VERSION + 1,
        command: rust_init::protocol::Command::Status,
    };
    stream
        .write_all(&encode_frame(&bad_version).unwrap())
        .unwrap();
    match read_reply_frame(&mut stream).unwrap().result {
        Response::Err { message } => assert!(
            message.contains("unsupported protocol version"),
            "got: {message}"
        ),
        other => panic!("wrong version should earn Err, got {other:?}"),
    }

    // The server is still alive and serving after all that abuse.
    let out = initctl(&socket_path, &["status"]);
    assert_success(&out);
    assert!(sleeper_line(&out).contains("running"));

    // SIGTERM the binary: clean shutdown, exit 0, no reboot (not PID 1).
    kill_process(
        Pid::from_raw(child.id() as i32).expect("child pid is non-zero"),
        Signal::Term,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "rust-init should exit 0 on SIGTERM");
                break;
            }
            Ok(None) => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("rust-init did not exit after SIGTERM");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}
