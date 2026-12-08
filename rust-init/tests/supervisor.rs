//! Supervision proof, run on this host: spawn real processes, kill
//! them, and verify the supervisor restarts (or doesn't) per policy.
//!
//! All tests in this file share one process, and `waitpid(None)`
//! reaps *any* child of the process — so the tests run serially
//! behind one mutex. Without it, one test's `pump()` could reap
//! another test's child.

use rust_init::manifest::RestartPolicy;
use rust_init::supervisor::{ServiceConfig, Supervisor};
use rustix::io::Errno;
use rustix::process::{kill_process, waitpid, Pid, Signal, WaitOptions};
use std::sync::Mutex;
use std::time::Duration;

static SERIAL: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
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
