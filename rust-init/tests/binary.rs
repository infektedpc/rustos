//! End-to-end proof of the real PID 1 loop on this host: run the
//! `rust-init` binary with a test manifest, kill its service, watch
//! it restart (which proves SIGCHLD reached the signalfd and the
//! poller loop reaped + respawned), then SIGTERM the binary and
//! watch it shut down cleanly without rebooting (it is not PID 1).
//!
//! The binary is single-threaded, so — unlike a test-harness
//! process — no other thread can steal its SIGCHLD.

use rustix::process::{kill_process, Pid, Signal};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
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
/// Returns the matching line.
fn wait_for_line(rx: &Receiver<String>, want: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                if line.contains(want) {
                    return line;
                }
            }
            Err(_) => panic!("timed out waiting for stdout line containing {want:?}"),
        }
    }
}

/// Parse the pid out of a "[init] <name> started (PID N)" line.
fn parse_started_pid(line: &str) -> u32 {
    let marker = "(PID ";
    let start = line.find(marker).expect("started line has a pid") + marker.len();
    let end = line[start..].find(')').expect("started line closes pid") + start;
    line[start..end].parse().expect("pid is a number")
}

fn kill(pid: u32, sig: Signal) {
    kill_process(Pid::from_raw(pid as i32).expect("pid is non-zero"), sig).unwrap();
}

#[test]
fn binary_supervises_and_shuts_down() {
    // A temp manifest with one Always service.
    let manifest_path =
        std::env::temp_dir().join(format!("rust-init-test-{}.toml", std::process::id()));
    std::fs::write(&manifest_path, MANIFEST).unwrap();

    let bin = env!("CARGO_BIN_EXE_rust-init");
    let mut child = Command::new(bin)
        .arg("--manifest")
        .arg(&manifest_path)
        .arg("--no-mount")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("rust-init binary runs");
    let rx = spawn_line_reader(&mut child);

    // The service starts...
    let first_line = wait_for_line(&rx, "sleeper started (PID ", Duration::from_secs(5));
    let first_pid = parse_started_pid(&first_line);

    // ...is killed (it lived < 1s, so the crash-loop guard delays
    // the restart by the spec's 1 second)...
    kill(first_pid, Signal::Term);
    let second_line = wait_for_line(&rx, "sleeper started (PID ", Duration::from_secs(5));
    let second_pid = parse_started_pid(&second_line);
    assert_ne!(
        first_pid, second_pid,
        "killed service must restart under a new pid"
    );

    // ...then the binary itself gets SIGTERM and must shut down
    // promptly instead of hanging — and exit 0, having skipped the
    // reboot because it is not PID 1.
    kill(child.id(), Signal::Term);
    let shutdown_line = wait_for_line(&rx, "Terminating services", Duration::from_secs(5));
    assert!(shutdown_line.contains("Terminating services"));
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

    let _ = std::fs::remove_file(&manifest_path);
}
