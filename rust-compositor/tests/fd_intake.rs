//! Fd intake: the binary reads its GPU fd on 3 and its input fd
//! on 4, exactly as the supervisor passes them. The binary is
//! spawned through a shell so fds 3 and 4 can be redirected
//! (`3</dev/null 4</tmp/events`); the mock backend proves intake
//! without needing a real GPU or DRM node.
//!
//! Positive case: fd 3 = /dev/null (a valid fd), fd 4 = a file
//! with two evdev key events — the binary must present frames,
//! log both keys, and exit 0 after `--frames 5`.
//! Negative case: fd 3 closed — the binary must fail cleanly
//! with "not a valid fd" instead of starting.

use std::process::Command;

fn event_bytes(code: u16, value: i32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[16..18].copy_from_slice(&1u16.to_ne_bytes()); // EV_KEY
    b[18..20].copy_from_slice(&code.to_ne_bytes());
    b[20..24].copy_from_slice(&value.to_ne_bytes());
    b
}

fn binary() -> String {
    env!("CARGO_BIN_EXE_rust-compositor").to_string()
}

#[test]
fn mock_mode_reads_fds_3_and_4() {
    let tag = format!("rust-compositor-intake-{}", std::process::id());
    let dir = std::env::temp_dir().join(&tag);
    std::fs::create_dir_all(&dir).unwrap();
    let events = dir.join("events");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&event_bytes(30, 1)); // KEY_A press
    bytes.extend_from_slice(&event_bytes(30, 0)); // KEY_A release
    std::fs::write(&events, &bytes).unwrap();

    let script = format!(
        "exec 3</dev/null 4<{}; exec {} --mock --frames 5 --seat-socket /tmp/no-such-seat-{}.sock",
        events.display(),
        binary(),
        std::process::id()
    );
    let out = Command::new("sh")
        .args(["-c", &script])
        .output()
        .expect("spawn rust-compositor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "binary failed: status={} stdout={stdout} stderr={stderr}",
        out.status
    );
    assert!(stdout.contains("backend mock up: 1024x768"), "{stdout}");
    assert!(stdout.contains("KEY_A"), "{stdout}");
    assert!(stdout.contains("presented 5 frame(s)"), "{stdout}");
    // The seat is down in this test; the compositor must say so
    // once and carry on, not die.
    assert!(stdout.contains("seat"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closed_gpu_fd_fails_cleanly() {
    let script = format!("exec 3<&- 4</dev/null; exec {} --mock --frames 1", binary());
    let out = Command::new("sh")
        .args(["-c", &script])
        .output()
        .expect("spawn rust-compositor");
    assert!(!out.status.success(), "binary started with fd 3 closed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a valid fd"), "{stderr}");
}
