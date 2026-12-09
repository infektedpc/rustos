//! Control API proof, run on this host: start/stop/restart/status
//! through `Supervisor::handle_command`, with real processes.
//!
//! Same serial-mutex pattern as `tests/supervisor.rs`: all tests in
//! this file share one process, and `waitpid(None)` reaps *any*
//! child of the process, so they run serially behind one mutex.

use rust_init::manifest::RestartPolicy;
use rust_init::protocol::{Command, RequestMsg, Response, ServiceState, PROTOCOL_VERSION};
use rust_init::supervisor::{ServiceConfig, Supervisor};
use rustix::process::{kill_process, Pid, Signal};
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
        ready_socket: None,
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

fn status(sup: &mut Supervisor) -> Vec<rust_init::protocol::ServiceStatus> {
    let req = RequestMsg::new(Command::Status);
    match sup.handle_command(&req).result {
        Response::Status { services } => services,
        other => panic!("status should answer Status, got {other:?}"),
    }
}

fn command_ok(sup: &mut Supervisor, cmd: Command) {
    let req = RequestMsg::new(cmd);
    let resp = sup.handle_command(&req);
    assert_eq!(resp.version, PROTOCOL_VERSION);
    assert!(
        matches!(resp.result, Response::Ok),
        "command should succeed, got {:?}",
        resp.result
    );
}

fn command_err(sup: &mut Supervisor, cmd: Command) -> String {
    let req = RequestMsg::new(cmd);
    match sup.handle_command(&req).result {
        Response::Err { message } => message,
        other => panic!("command should fail, got {other:?}"),
    }
}

#[test]
fn stop_start_round_trip_uses_new_pids() {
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

    command_ok(
        &mut sup,
        Command::Stop {
            name: "sleeper".to_string(),
        },
    );
    assert!(!sup.is_running(0), "stopped service must not be running");
    let st = &status(&mut sup)[0];
    assert_eq!(st.state, ServiceState::Stopped);
    assert_eq!(st.pid, None);
    assert_eq!(st.restarts, 0, "no respawn happened yet");
    assert!(
        st.last_exit.as_deref().unwrap_or("").contains("signal: 9"),
        "stop kills with SIGKILL, got {:?}",
        st.last_exit
    );

    command_ok(
        &mut sup,
        Command::Start {
            name: "sleeper".to_string(),
        },
    );
    let second = sup.child_pid(0).expect("service should be running again");
    assert_ne!(first, second, "restarted service must have a new pid");
    let st = &status(&mut sup)[0];
    assert_eq!(st.state, ServiceState::Running);
    assert_eq!(st.pid, Some(second));
    assert_eq!(st.restarts, 1);
    sup.shutdown();
}

#[test]
fn stopped_service_is_not_restarted_by_policy() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    command_ok(
        &mut sup,
        Command::Stop {
            name: "sleeper".to_string(),
        },
    );
    // Pump repeatedly, past the crash window: a manual stop must
    // never be treated as a crash.
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(100));
        sup.pump();
    }
    assert!(!sup.is_running(0), "stopped service must stay stopped");
    assert!(!sup.restart_pending(0));
    assert_eq!(sup.services[0].restarts, 1, "no respawn happened");
    sup.shutdown();
}

#[test]
fn restart_changes_pid_and_starts_a_stopped_service() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    let first = sup.child_pid(0).unwrap();
    std::thread::sleep(Duration::from_millis(300)); // past the crash window
    command_ok(
        &mut sup,
        Command::Restart {
            name: "sleeper".to_string(),
        },
    );
    let second = sup.child_pid(0).expect("restarted service should run");
    assert_ne!(first, second);

    // Restarting a stopped service just starts it.
    command_ok(
        &mut sup,
        Command::Stop {
            name: "sleeper".to_string(),
        },
    );
    command_ok(
        &mut sup,
        Command::Restart {
            name: "sleeper".to_string(),
        },
    );
    let third = sup.child_pid(0).expect("restarted service should run");
    assert_ne!(second, third);
    sup.shutdown();
}

#[test]
fn unknown_service_and_bad_state_are_errors() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();

    for cmd in [
        Command::Start {
            name: "nope".to_string(),
        },
        Command::Stop {
            name: "nope".to_string(),
        },
        Command::Restart {
            name: "nope".to_string(),
        },
    ] {
        let err = command_err(&mut sup, cmd);
        assert!(err.contains("unknown service 'nope'"), "got: {err}");
    }

    // Starting a running service, and stopping a stopped one, are errors.
    let err = command_err(
        &mut sup,
        Command::Start {
            name: "sleeper".to_string(),
        },
    );
    assert!(err.contains("already running"), "got: {err}");
    command_ok(
        &mut sup,
        Command::Stop {
            name: "sleeper".to_string(),
        },
    );
    let err = command_err(
        &mut sup,
        Command::Stop {
            name: "sleeper".to_string(),
        },
    );
    assert!(err.contains("not running"), "got: {err}");
    sup.shutdown();
}

#[test]
fn status_reports_crash_and_waiting_state() {
    let _guard = lock();
    // /bin/false exits 1 immediately: a crash inside the window, so
    // the service waits out its delay.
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
    let st = &status(&mut sup)[0];
    assert_eq!(st.state, ServiceState::Waiting);
    assert_eq!(st.pid, None);
    assert_eq!(
        st.last_exit.as_deref(),
        Some("exit code 1"),
        "last exit must be recorded"
    );
    sup.shutdown();

    // A killed Always service respawns: restarts and last exit move.
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    let first = sup.child_pid(0).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    kill(first);
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    let st = &status(&mut sup)[0];
    assert_eq!(st.state, ServiceState::Running);
    assert_eq!(st.restarts, 1);
    assert_eq!(
        st.last_exit.as_deref(),
        Some("killed by signal 15"),
        "SIGTERM kill must be recorded"
    );
    sup.shutdown();
}

#[test]
fn stop_cancels_a_pending_crash_restart() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "fails",
        "/bin/false",
        &[],
        RestartPolicy::Always,
    )]);
    fast(&mut sup);
    sup.spawn_all();
    std::thread::sleep(Duration::from_millis(100));
    sup.pump();
    assert!(sup.restart_pending(0), "crash should be waiting");
    command_ok(
        &mut sup,
        Command::Stop {
            name: "fails".to_string(),
        },
    );
    std::thread::sleep(Duration::from_millis(300));
    sup.pump();
    assert!(!sup.is_running(0), "stopped crash-loop must stay down");
    assert!(!sup.restart_pending(0));
    sup.shutdown();
}

#[test]
fn wrong_protocol_version_is_an_error_reply() {
    let _guard = lock();
    let mut sup = Supervisor::new(vec![config(
        "sleeper",
        "/bin/sleep",
        &["60"],
        RestartPolicy::Always,
    )]);
    let req = RequestMsg {
        version: 99,
        command: Command::Status,
    };
    match sup.handle_command(&req).result {
        Response::Err { message } => {
            assert!(
                message.contains("unsupported protocol version 99"),
                "got: {message}"
            )
        }
        other => panic!("wrong version should fail, got {other:?}"),
    }
    sup.shutdown();
}
