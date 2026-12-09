//! Supervision proof, run on this host: spawn real processes, kill
//! them, and verify the supervisor restarts (or doesn't) per policy.
//!
//! All tests in this file share one process, and `waitpid(None)`
//! reaps *any* child of the process — so the tests run serially
//! behind one mutex. Without it, one test's `pump()` could reap
//! another test's child.

use rust_init::manifest::{Capability, RestartPolicy};
use rust_init::supervisor::{ServiceConfig, Supervisor};
use rustix::io::Errno;
use rustix::process::{kill_process, waitpid, Pid, Signal, WaitOptions};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A unique temp path for this test process.
fn unique_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "rust-init-cap-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

/// Pump the supervisor until service `idx` has no running child, or
/// panic after `timeout`. (Services under test exit on their own.)
fn wait_until_dead(sup: &mut Supervisor, idx: usize, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while sup.is_running(idx) || sup.restart_pending(idx) {
        if std::time::Instant::now() > deadline {
            sup.shutdown();
            panic!("service {idx} did not stop within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
        sup.pump();
    }
}

fn config_with_caps(
    name: &str,
    exec: &str,
    args: &[&str],
    restart: RestartPolicy,
    capabilities: Vec<Capability>,
) -> ServiceConfig {
    ServiceConfig {
        name: name.to_string(),
        exec: exec.to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        restart,
        after: vec![],
        capabilities,
    }
}

fn config(name: &str, exec: &str, args: &[&str], restart: RestartPolicy) -> ServiceConfig {
    ServiceConfig {
        name: name.to_string(),
        exec: exec.to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        restart,
        after: vec![],
        capabilities: vec![],
    }
}

/// Short crash window/delay so the guard tests run in milliseconds
/// instead of the spec's 1-second defaults.
fn fast(sup: &mut Supervisor) {
    sup.crash_window = Duration::from_millis(200);
    sup.crash_delay = Duration::from_millis(200);
}

fn kill(pid: u32) {
    kill_process(
        Pid::from_raw(pid as i32).expect("test child pid is non-zero"),
        Signal::Term,
    )
    .unwrap();
}

#[test]
fn always_policy_restarts_after_kill() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    let first = sup.child_pid(0).expect("service should be running");
    // Let it live past the crash window, so the kill counts as a
    // normal exit and the restart is immediate, not delayed.
    std::thread::sleep(Duration::from_millis(300));
    kill(first);
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert!(sup.is_running(0), "Always service should have restarted");
    let second = sup.child_pid(0).unwrap();
    assert_ne!(first, second, "restarted service should have a new pid");
    assert_eq!(sup.services[0].restarts, 2);
    sup.shutdown();
}

#[test]
fn on_failure_restarts_only_on_failure() {
    let _guard = lock();
    // /bin/false exits 1 immediately: a crash inside the window,
    // so the restart is delayed by the guard — then it respawns.
    let mut sup = Supervisor::new(vec![config(
        "fails",
        "/bin/false",
        &[],
        RestartPolicy::OnFailure,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert!(
        !sup.is_running(0),
        "crashed service should wait out its delay"
    );
    assert!(sup.restart_pending(0));
    std::thread::sleep(Duration::from_millis(250));
    sup.pump();
    assert!(sup.is_running(0), "service should respawn after the delay");
    assert_eq!(sup.services[0].restarts, 2);
    sup.shutdown();

    // /bin/true exits 0: a clean exit is never restarted.
    let mut sup = Supervisor::new(vec![config(
        "ok",
        "/bin/true",
        &[],
        RestartPolicy::OnFailure,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert!(!sup.is_running(0));
    assert!(!sup.restart_pending(0));
    assert_eq!(sup.services[0].restarts, 1);
    sup.shutdown();
}

#[test]
fn never_policy_stays_dead() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Never,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    let pid = sup.child_pid(0).unwrap();
    kill(pid);
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert!(!sup.is_running(0));
    assert!(!sup.restart_pending(0));
    assert_eq!(sup.services[0].restarts, 1);
    sup.shutdown();
}

#[test]
fn crash_loop_guard_delays_rapid_restart() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "fails",
        "/bin/false",
        &[],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    assert_eq!(sup.services[0].restarts, 1);
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    // Crashed inside the window: no immediate respawn.
    assert_eq!(sup.services[0].restarts, 1);
    assert!(sup.restart_pending(0));
    // Pumping again before the deadline still does not respawn.
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert_eq!(sup.services[0].restarts, 1);
    // After the deadline it respawns exactly once.
    std::thread::sleep(Duration::from_millis(150));
    sup.pump();
    assert_eq!(sup.services[0].restarts, 2);
    sup.shutdown();
}

#[test]
fn orphan_child_is_reaped_silently() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    let svc_pid = sup.child_pid(0).unwrap();
    // A child the supervisor did not spawn.
    let orphan = std::process::Command::new("/bin/true").spawn().unwrap();
    let orphan_pid = orphan.id() as i32;
    std::thread::sleep(Duration::from_millis(100));
    // pump() must reap the orphan without touching the service.
    sup.pump();
    assert_eq!(
        sup.child_pid(0),
        Some(svc_pid),
        "supervised service untouched"
    );
    // Proof the orphan was reaped: waitpid on it now fails ECHILD.
    let err = waitpid(
        Some(Pid::from_raw(orphan_pid).expect("orphan pid is non-zero")),
        WaitOptions::NOHANG,
    )
    .unwrap_err();
    assert_eq!(err, Errno::CHILD);
    // The Child handle is stale (already reaped); drop it without waiting.
    std::mem::forget(orphan);
    sup.shutdown();
}

#[test]
fn shutdown_terminates_services() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![
        config("a", "/bin/sleep", &["60"], RestartPolicy::Always),
        config("b", "/bin/sleep", &["60"], RestartPolicy::Never),
    ]);
    fast(&mut sup);
    sup.spawn_all();
    let pids: Vec<u32> = (0..2).map(|i| sup.child_pid(i).unwrap()).collect();
    sup.shutdown();
    assert!(!sup.is_running(0) && !sup.is_running(1));
    assert!(sup.pid_map.is_empty());
    // Both processes are gone and reaped: waitpid on them is ECHILD.
    for pid in pids {
        let err = waitpid(
            Some(Pid::from_raw(pid as i32).expect("service pid is non-zero")),
            WaitOptions::NOHANG,
        )
        .unwrap_err();
        assert_eq!(err, Errno::CHILD);
    }
}

// -- Capability enforcement (spec Part 1 item 3) ------------------
//
// The supervisor opens each `DeviceAccess` entry and passes the fd
// down at fds 3, 4, 5, ... in manifest order. `fd-probe` is the
// witness: it reads a named fd and writes what it got into a file,
// so the test can prove the child really received a working fd.

#[test]
fn capability_fd_is_passed_to_child() {
    let _guard = lock();
    let device = unique_path("device");
    std::fs::write(&device, "hello-capability\n").unwrap();
    let out = unique_path("out");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "probe",
        probe,
        &["3", out.to_str().unwrap()],
        RestartPolicy::Never,
        vec![Capability::DeviceAccess(
            device.to_str().unwrap().to_string(),
        )],
    )]);
    fast(&mut sup);
    sup.spawn_all();
    assert!(sup.is_running(0), "probe service should have started");
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    assert_eq!(sup.services[0].restarts, 1);
    // The child read fd 3 and wrote exactly what the device held.
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "hello-capability\n");
    let _ = std::fs::remove_file(&device);
    let _ = std::fs::remove_file(&out);
    sup.shutdown();
}

#[test]
fn capability_fds_land_in_manifest_order() {
    let _guard = lock();
    let first = unique_path("first");
    let second = unique_path("second");
    std::fs::write(&first, "first-file\n").unwrap();
    std::fs::write(&second, "second-file\n").unwrap();
    let out_first = unique_path("out-first");
    let out_second = unique_path("out-second");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "probe",
        probe,
        &[
            "3",
            out_first.to_str().unwrap(),
            "4",
            out_second.to_str().unwrap(),
        ],
        RestartPolicy::Never,
        vec![
            Capability::DeviceAccess(first.to_str().unwrap().to_string()),
            Capability::DeviceAccess(second.to_str().unwrap().to_string()),
        ],
    )]);
    fast(&mut sup);
    sup.spawn_all();
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    // First capability -> fd 3, second -> fd 4. A swap here would
    // swap the outputs.
    assert_eq!(std::fs::read_to_string(&out_first).unwrap(), "first-file\n");
    assert_eq!(
        std::fs::read_to_string(&out_second).unwrap(),
        "second-file\n"
    );
    for p in [&first, &second, &out_first, &out_second] {
        let _ = std::fs::remove_file(p);
    }
    sup.shutdown();
}

#[test]
fn other_capability_takes_no_fd_number() {
    let _guard = lock();
    let device = unique_path("device");
    std::fs::write(&device, "only-device\n").unwrap();
    let out = unique_path("out");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "probe",
        probe,
        &["3", out.to_str().unwrap()],
        RestartPolicy::Never,
        vec![
            Capability::Other("something-else".to_string()),
            Capability::DeviceAccess(device.to_str().unwrap().to_string()),
        ],
    )]);
    fast(&mut sup);
    sup.spawn_all();
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    // The `Other` entry consumed no fd number: the device is fd 3.
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "only-device\n");
    let _ = std::fs::remove_file(&device);
    let _ = std::fs::remove_file(&out);
    sup.shutdown();
}

#[test]
fn missing_device_fails_spawn_cleanly() {
    let _guard = lock();
    let missing = "/nonexistent/rust-init-test-device";
    let mut sup = Supervisor::new(vec![
        config_with_caps(
            "broken",
            "/bin/true",
            &[],
            RestartPolicy::Never,
            vec![Capability::DeviceAccess(missing.to_string())],
        ),
        config("sleeper", "/bin/sleep", &["60"], RestartPolicy::Always),
    ]);
    fast(&mut sup);
    sup.spawn_all();
    // The broken service never started; the supervisor is alive and
    // the healthy service runs beside it.
    assert!(!sup.is_running(0), "missing device must fail the spawn");
    assert!(sup.is_running(1), "supervisor must stay alive");
    // A manual start fails too, naming the device.
    let err = sup.start_service("broken").unwrap_err();
    assert!(
        err.contains(missing),
        "spawn error must name the device: {err}"
    );
    assert!(!sup.is_running(0));
    sup.shutdown();
}

#[test]
fn directory_capability_fails_spawn_cleanly() {
    let _guard = lock();
    // A directory is not a device node: opening it read-write fails
    // (EISDIR), and that must fail the spawn, not PID 1.
    let dir = std::env::temp_dir();
    let mut sup = Supervisor::new(vec![config_with_caps(
        "dir",
        "/bin/true",
        &[],
        RestartPolicy::Never,
        vec![Capability::DeviceAccess(dir.to_str().unwrap().to_string())],
    )]);
    fast(&mut sup);
    sup.spawn_all();
    assert!(!sup.is_running(0), "directory device must fail the spawn");
    let err = sup.start_service("dir").unwrap_err();
    assert!(
        err.contains("cannot open device"),
        "spawn error must name the failure: {err}"
    );
    sup.shutdown();
}
