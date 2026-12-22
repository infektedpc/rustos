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
        ready_socket: None,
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
        ready_socket: None,
        capabilities: vec![],
    }
}

/// Like `config`, but with an `after` list and a `ready_socket`.
fn config_dep(
    name: &str,
    exec: &str,
    args: &[&str],
    restart: RestartPolicy,
    after: &[&str],
    ready_socket: Option<&str>,
) -> ServiceConfig {
    ServiceConfig {
        name: name.to_string(),
        exec: exec.to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        restart,
        after: after.iter().map(|s| s.to_string()).collect(),
        ready_socket: ready_socket.map(|s| s.to_string()),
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

// -- Dependency ordering & readiness (spec Part 1 item 1) --------
//
// A service in another service's `after` list must be *ready*
// before the dependent spawns: running, and — if it declares a
// `ready_socket` — with that socket path in existence. The fake
// seat daemon here is the real `rust-seat` binary, delayed by a
// shell wrapper so its socket appears a second after spawn.

/// Pump until service `idx` is running, or panic after `timeout`.
fn wait_until_running(sup: &mut Supervisor, idx: usize, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while !sup.is_running(idx) {
        if std::time::Instant::now() > deadline {
            sup.shutdown();
            panic!("service {idx} did not start within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
        sup.pump();
    }
}

#[test]
fn spawn_order_follows_after_not_manifest_order() {
    let _guard = lock();
    // The manifest lists the compositor FIRST — the sort, not the
    // file, decides the spawn order.
    let mut sup = Supervisor::new(vec![
        config_dep(
            "compositor",
            "/bin/sleep",
            &["60"],
            RestartPolicy::OnFailure,
            &["seat-manager"],
            None,
        ),
        config_dep(
            "seat-manager",
            "/bin/sleep",
            &["60"],
            RestartPolicy::OnFailure,
            &[],
            None,
        ),
    ]);
    fast(&mut sup);
    sup.spawn_all();
    assert!(sup.is_running(0) && sup.is_running(1), "both should spawn");
    // The dependency started first, even though it is second in
    // the manifest.
    let seat_start = sup.services[1].last_start.unwrap();
    let comp_start = sup.services[0].last_start.unwrap();
    assert!(
        seat_start <= comp_start,
        "seat-manager must spawn before its dependent"
    );
    sup.shutdown();
}

#[test]
fn dependent_spawns_only_after_dependency_is_ready() {
    let _guard = lock();
    let sock = unique_path("seat.sock");
    let seat_bin = env!("CARGO_BIN_EXE_rust-seat");
    // The seat daemon starts a second late: the shell wrapper
    // sleeps before exec'ing rust-seat, so its socket does not
    // exist at spawn time.
    let delayed = format!(
        "sleep 1; exec {seat_bin} --socket {} --gpu /dev/null",
        sock.display()
    );
    let mut sup = Supervisor::new(vec![
        config_dep(
            "seat-manager",
            "/bin/sh",
            &["-c", &delayed],
            RestartPolicy::OnFailure,
            &[],
            Some(sock.to_str().unwrap()),
        ),
        config_dep(
            "compositor",
            "/bin/sleep",
            &["60"],
            RestartPolicy::OnFailure,
            &["seat-manager"],
            None,
        ),
    ]);
    fast(&mut sup);
    sup.spawn_all();
    // The seat daemon (shell) is running, but its socket does not
    // exist yet — so the compositor must be waiting, not running.
    assert!(sup.is_running(0), "seat-manager should be running");
    assert!(
        !sup.is_running(1),
        "compositor must wait for the seat socket"
    );
    assert!(sup.is_waiting(1), "compositor should report waiting");
    assert_eq!(sup.services[1].waiting_on, vec!["seat-manager".to_string()]);
    // Once the socket appears (after the 1s sleep), the compositor
    // spawns on its own — no operator action.
    wait_until_running(&mut sup, 1, Duration::from_secs(5));
    assert!(sup.is_running(0), "seat-manager should still be running");
    assert!(!sup.is_waiting(1), "compositor should no longer be waiting");
    assert_eq!(sup.services[1].restarts, 1);
    let _ = std::fs::remove_file(&sock);
    sup.shutdown();
}

#[test]
fn never_ready_dependency_blocks_without_wedging() {
    let _guard = lock();
    let never_sock = unique_path("never.sock");
    let mut sup = Supervisor::new(vec![
        config_dep(
            "seat-manager",
            "/bin/sleep",
            &["60"],
            RestartPolicy::Never,
            &[],
            Some(never_sock.to_str().unwrap()),
        ),
        config_dep(
            "compositor",
            "/bin/sleep",
            &["60"],
            RestartPolicy::Never,
            &["seat-manager"],
            None,
        ),
        config("independent", "/bin/sleep", &["60"], RestartPolicy::Never),
    ]);
    fast(&mut sup);
    sup.spawn_all();
    // The dependency runs, but its socket never appears — the
    // dependent waits forever, the independent service runs.
    assert!(sup.is_running(0), "seat-manager should be running");
    assert!(!sup.is_running(1), "compositor must never spawn");
    assert!(sup.is_waiting(1), "compositor should report waiting");
    assert!(sup.is_running(2), "independent service must run");
    // initctl keeps working while the dependent waits: status
    // answers, and the independent service can be stopped and
    // started again.
    use rust_init::protocol::{Command, RequestMsg, Response, ServiceState};
    let status =
        |sup: &mut Supervisor| match sup.handle_command(&RequestMsg::new(Command::Status)).result {
            Response::Status { services } => services,
            other => panic!("status should answer Status, got {other:?}"),
        };
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(100));
        sup.pump();
        let services = status(&mut sup);
        assert_eq!(services[1].state, ServiceState::Waiting);
        assert_eq!(services[1].waiting_on, vec!["seat-manager".to_string()]);
        assert_eq!(services[2].state, ServiceState::Running);
    }
    assert!(!sup.is_running(1), "compositor must still be waiting");
    sup.stop_service("independent").unwrap();
    assert!(!sup.is_running(2));
    sup.start_service("independent").unwrap();
    assert!(sup.is_running(2));
    // A manual start of the blocked dependent fails fast, naming
    // the blocker — it does not queue silently.
    let err = sup.start_service("compositor").unwrap_err();
    assert!(
        err.contains("seat-manager"),
        "start error must name the blocker: {err}"
    );
    assert!(!sup.is_running(1));
    sup.shutdown();
}

#[test]
fn stop_dependency_keeps_dependent_running_and_respawn_waits() {
    let _guard = lock();
    let sock = unique_path("seat.sock");
    let seat_bin = env!("CARGO_BIN_EXE_rust-seat");
    let mut sup = Supervisor::new(vec![
        config_dep(
            "seat-manager",
            seat_bin,
            &["--socket", sock.to_str().unwrap(), "--gpu", "/dev/null"],
            RestartPolicy::Always,
            &[],
            Some(sock.to_str().unwrap()),
        ),
        config_dep(
            "compositor",
            "/bin/sleep",
            &["60"],
            RestartPolicy::Always,
            &["seat-manager"],
            None,
        ),
    ]);
    fast(&mut sup);
    sup.spawn_all();
    wait_until_running(&mut sup, 1, Duration::from_secs(5));
    let first_comp = sup.child_pid(1).unwrap();
    // Stopping the seat daemon does NOT stop the compositor — it
    // keeps running with the fds it already holds.
    sup.stop_service("seat-manager").unwrap();
    assert!(!sup.is_running(0), "seat-manager should be stopped");
    assert!(sup.is_running(1), "compositor must keep running");
    assert_eq!(sup.child_pid(1), Some(first_comp));
    // But if the compositor now exits, it waits instead of
    // respawning into a seat-less setup.
    kill(first_comp);
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert!(
        !sup.is_running(1),
        "compositor must not respawn without its seat"
    );
    assert!(sup.is_waiting(1));
    assert_eq!(sup.services[1].waiting_on, vec!["seat-manager".to_string()]);
    // A manual start also fails while the seat is down.
    let err = sup.start_service("compositor").unwrap_err();
    assert!(err.contains("seat-manager"), "got: {err}");
    // Start the seat daemon again: the compositor respawns on its
    // own once the socket is back.
    sup.start_service("seat-manager").unwrap();
    wait_until_running(&mut sup, 1, Duration::from_secs(5));
    assert_ne!(
        sup.child_pid(1),
        Some(first_comp),
        "compositor should respawn under a new pid"
    );
    let _ = std::fs::remove_file(&sock);
    sup.shutdown();
}

// -- Seat-backed capabilities (spec Part 1 item 3 + Part 3b) -------
//
// A `SeatAccess(name)` capability is fulfilled by asking the seat
// daemon for the named device over its socket at spawn time, and
// the received fd lands on the same fd numbers (3, 4, 5, ... in
// manifest order) as a `DeviceAccess` entry. The seat daemon here
// is the real `rust-seat` binary with stand-in devices (`/dev/null`
// as the GPU, a temp file as an input node — this VM has no GPU),
// spawned directly by the test (not supervised) on its own socket
// path; the supervisor is pointed at that socket with
// `set_seat_socket`.

/// Wait for a socket file to appear (the daemon binds + listens
/// before its accept loop, so the socket is usable once it exists).
fn wait_for_socket(path: &std::path::Path, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while !path.exists() {
        if std::time::Instant::now() > deadline {
            panic!("seat socket {path:?} did not appear within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Spawn the real `rust-seat` binary with stand-in devices.
/// `--console /nonexistent/...` forces VT detection off: the socket
/// commands are the only switch path, on every host. Returned as a
/// [`SeatGuard`] so the daemon is SIGTERMed even when the test
/// panics — an orphaned daemon holds the test binary's output
/// pipes open, and `cargo test` then waits forever for EOF that
/// never comes.
fn spawn_seat(socket: &std::path::Path, gpu: &str, inputs: &[std::path::PathBuf]) -> SeatGuard {
    let bin = env!("CARGO_BIN_EXE_rust-seat");
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--socket")
        .arg(socket)
        .arg("--gpu")
        .arg(gpu)
        .arg("--console")
        .arg("/nonexistent/rust-init-test-console");
    for input in inputs {
        cmd.arg("--input").arg(input);
    }
    let child = cmd
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .expect("rust-seat binary runs");
    SeatGuard(Some(child))
}

/// A `rust-seat` daemon that is SIGTERMed on drop (see
/// [`spawn_seat`]). `stop` does it explicitly; dropping without
/// stopping does the same thing, so a panicking test cannot leave
/// an orphan behind.
struct SeatGuard(Option<std::process::Child>);

impl SeatGuard {
    fn stop(&mut self) {
        if let Some(child) = self.0.take() {
            stop_seat(child);
        }
    }
}

impl Drop for SeatGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// SIGTERM the daemon and wait for it to exit. Tolerant of the
/// daemon already having been reaped — the supervisor's `pump()`
/// reaps *any* child of the test process, so by the time this runs
/// the pid may already be gone.
fn stop_seat(mut child: std::process::Child) {
    let _ = kill_process(
        Pid::from_raw(child.id() as i32).expect("daemon pid is non-zero"),
        Signal::Term,
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // Already reaped (by the supervisor's pump): gone is gone.
            Err(_) => return,
        }
    }
}

#[test]
fn seat_access_fd_is_passed_to_child() {
    let _guard = lock();
    let sock = unique_path("seat.sock");
    let input = unique_path("input");
    std::fs::write(&input, "seat-input-bytes\n").unwrap();
    let mut daemon = spawn_seat(&sock, "/dev/null", std::slice::from_ref(&input));
    wait_for_socket(&sock, Duration::from_secs(5));
    let out = unique_path("out");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "probe",
        probe,
        &["3", out.to_str().unwrap()],
        RestartPolicy::Never,
        vec![Capability::SeatAccess("input0".to_string())],
    )]);
    sup.set_seat_socket(sock.to_str().unwrap());
    fast(&mut sup);
    sup.spawn_all();
    assert!(sup.is_running(0), "probe service should have started");
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    assert_eq!(sup.services[0].restarts, 1);
    // The child read fd 3 and wrote exactly what the seat-served
    // input node held — the fd came from the daemon, not from PID 1
    // opening the file itself.
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "seat-input-bytes\n");
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&out);
    daemon.stop();
    sup.shutdown();
}

#[test]
fn seat_and_device_capabilities_land_in_manifest_order() {
    let _guard = lock();
    let sock = unique_path("seat.sock");
    let input = unique_path("input");
    std::fs::write(&input, "seat-input\n").unwrap();
    let first = unique_path("first");
    std::fs::write(&first, "first-file\n").unwrap();
    let mut daemon = spawn_seat(&sock, "/dev/null", std::slice::from_ref(&input));
    wait_for_socket(&sock, Duration::from_secs(5));
    let out_seat = unique_path("out-seat");
    let out_dev = unique_path("out-dev");
    let out_gpu = unique_path("out-gpu");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "probe",
        probe,
        &[
            "3",
            out_seat.to_str().unwrap(),
            "4",
            out_dev.to_str().unwrap(),
            "5",
            out_gpu.to_str().unwrap(),
        ],
        RestartPolicy::Never,
        vec![
            Capability::SeatAccess("input0".to_string()),
            Capability::DeviceAccess(first.to_str().unwrap().to_string()),
            Capability::SeatAccess("gpu".to_string()),
        ],
    )]);
    sup.set_seat_socket(sock.to_str().unwrap());
    fast(&mut sup);
    sup.spawn_all();
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    // Manifest order, not kind order: SeatAccess(input0) -> fd 3,
    // DeviceAccess -> fd 4, SeatAccess(gpu) -> fd 5. The GPU is
    // /dev/null, so fd 5 reads EOF (an empty file).
    assert_eq!(std::fs::read_to_string(&out_seat).unwrap(), "seat-input\n");
    assert_eq!(std::fs::read_to_string(&out_dev).unwrap(), "first-file\n");
    assert_eq!(std::fs::read_to_string(&out_gpu).unwrap(), "");
    for p in [&input, &first, &out_seat, &out_dev, &out_gpu] {
        let _ = std::fs::remove_file(p);
    }
    daemon.stop();
    sup.shutdown();
}

/// REPLACES seat_daemon_down_fails_spawn_cleanly. No daemon at
/// all: the service still spawns, fd 3 is the /dev/null
/// placeholder (reads EOF), and the healthy neighbour is
/// unaffected. This is the 2026-12-17 stall regression test.
#[test]
fn seat_daemon_down_degrades_to_placeholder_and_spawns() {
    let _guard = lock();
    // No daemon at all: the socket path does not exist.
    let sock = unique_path("seat.sock");
    let out = unique_path("out");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![
        config_with_caps(
            "degraded",
            probe,
            &["3", out.to_str().unwrap()],
            RestartPolicy::Never,
            vec![Capability::SeatAccess("gpu".to_string())],
        ),
        config("sleeper", "/bin/sleep", &["60"], RestartPolicy::Always),
    ]);
    sup.set_seat_socket(sock.to_str().unwrap());
    fast(&mut sup);
    sup.spawn_all();
    assert!(sup.is_running(1), "supervisor must stay alive");
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    // The probe ran to completion and fd 3 read as EOF: it got
    // the /dev/null placeholder, not a spawn failure.
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "");
    let _ = std::fs::remove_file(&out);
    sup.shutdown();
}

/// REPLACES unknown_seat_device_fails_spawn_cleanly. Daemon up,
/// device name unknown: same degrade — placeholder, spawn proceeds.
#[test]
fn unknown_seat_device_degrades_to_placeholder_and_spawns() {
    let _guard = lock();
    let sock = unique_path("seat.sock");
    let input = unique_path("input");
    std::fs::write(&input, "x\n").unwrap();
    let mut daemon = spawn_seat(&sock, "/dev/null", std::slice::from_ref(&input));
    wait_for_socket(&sock, Duration::from_secs(5));
    let out = unique_path("out");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "degraded",
        probe,
        &["3", out.to_str().unwrap()],
        RestartPolicy::Never,
        vec![Capability::SeatAccess("input9".to_string())],
    )]);
    sup.set_seat_socket(sock.to_str().unwrap());
    fast(&mut sup);
    sup.spawn_all();
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "");
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&out);
    daemon.stop();
    sup.shutdown();
}

/// REPLACES unavailable_seat_device_fails_spawn_cleanly. Daemon
/// up, GPU node unopenable so the device is registered
/// unavailable (the missing-DRM-module boot): placeholder, spawn
/// proceeds — shell-host then drops to mock scanout on its side.
#[test]
fn unavailable_seat_device_degrades_to_placeholder_and_spawns() {
    let _guard = lock();
    let sock = unique_path("seat.sock");
    let input = unique_path("input");
    std::fs::write(&input, "x\n").unwrap();
    let mut daemon = spawn_seat(
        &sock,
        "/nonexistent/rust-init-test-gpu",
        std::slice::from_ref(&input),
    );
    wait_for_socket(&sock, Duration::from_secs(5));
    let out = unique_path("out");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "degraded",
        probe,
        &["3", out.to_str().unwrap()],
        RestartPolicy::Never,
        vec![Capability::SeatAccess("gpu".to_string())],
    )]);
    sup.set_seat_socket(sock.to_str().unwrap());
    fast(&mut sup);
    sup.spawn_all();
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "");
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&out);
    daemon.stop();
    sup.shutdown();
}

/// NEW. End-to-end fd numbering under degrade: a degraded
/// SeatAccess at fd 3 must not shift the real DeviceAccess fd
/// after it — the child still finds the device at fd 4.
#[test]
fn degraded_seat_access_preserves_child_fd_numbers() {
    let _guard = lock();
    // No daemon: SeatAccess(gpu) degrades to the placeholder.
    let sock = unique_path("seat.sock");
    let device = unique_path("device");
    std::fs::write(&device, "real-device\n").unwrap();
    let out_placeholder = unique_path("out-placeholder");
    let out_device = unique_path("out-device");
    let probe = env!("CARGO_BIN_EXE_fd-probe");
    let mut sup = Supervisor::new(vec![config_with_caps(
        "probe",
        probe,
        &[
            "3",
            out_placeholder.to_str().unwrap(),
            "4",
            out_device.to_str().unwrap(),
        ],
        RestartPolicy::Never,
        vec![
            Capability::SeatAccess("gpu".to_string()),
            Capability::DeviceAccess(device.to_str().unwrap().to_string()),
        ],
    )]);
    sup.set_seat_socket(sock.to_str().unwrap());
    fast(&mut sup);
    sup.spawn_all();
    wait_until_dead(&mut sup, 0, Duration::from_secs(5));
    assert_eq!(
        std::fs::read_to_string(&out_placeholder).unwrap(),
        "",
        "fd 3: /dev/null placeholder"
    );
    assert_eq!(
        std::fs::read_to_string(&out_device).unwrap(),
        "real-device\n",
        "fd 4: real device, unshifted by the degrade at fd 3"
    );
    for p in [&device, &out_placeholder, &out_device] {
        let _ = std::fs::remove_file(p);
    }
    sup.shutdown();
}

/// One-shot provisioning shape: a `restart = "Never"` service
/// that exits 0 satisfies dependents' `after`; a failed
/// one-shot keeps them blocked.
#[test]
fn completed_one_shot_releases_dependents_failed_one_does_not() {
    let _guard = lock();
    for (exec, should_run) in [("/bin/true", true), ("/bin/false", false)] {
        let mut sup = Supervisor::new(vec![
            config("provision", exec, &[], RestartPolicy::Never),
            config_dep(
                "dependent",
                "/bin/sleep",
                &["30"],
                RestartPolicy::Never,
                &["provision"],
                None,
            ),
        ]);
        fast(&mut sup);
        sup.spawn_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            sup.pump();
            sup.release_waiting();
            if sup.is_running(1) == should_run && !sup.is_running(0) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "dependent running={} expected {should_run} for {exec}",
                sup.is_running(1)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            sup.is_ready(0),
            should_run,
            "provision readiness for {exec}"
        );
        sup.shutdown();
    }
}
