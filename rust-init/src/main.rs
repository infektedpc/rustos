//! `rust-init` binary — the PID 1 event loop (spec prototype §3a).
//!
//! 1. Mount `/proc`, `/sys`, `/dev`, `/tmp` (Stage 0).
//! 2. Set up signalfd + epoll.
//! 3. Load services (from `--manifest`, else
//!    `/etc/rust-init/services.toml`, else the spec's built-in
//!    seat-manager + compositor) and spawn them.
//! 4. Supervise until SIGTERM/SIGINT, then terminate services and
//!    power off. Alongside, the initctl control socket (spec Part 1
//!    item 4) serves start/stop/restart/status commands on the same
//!    single-threaded event loop — no new threads.
//!
//! Two safety deviations from the spec prototype, both documented in
//! the README: the crash-loop delay is deadline-based (the loop stays
//! responsive), and the final `reboot(PowerOff)` only fires when this
//! process really is PID 1 — so a smoke test on a dev host can never
//! reboot the machine by accident.

use polling::{Event, Events, Poller};
use rust_init::control::{ControlServer, CONTROL_LISTENER_KEY, DEFAULT_SOCKET_PATH};
use rust_init::manifest::Manifest;
use rust_init::mounts::mount_virtual_filesystems;
use rust_init::signals::{read_signals, setup_signalfd, signal_action, SignalAction};
use rust_init::supervisor::{ServiceConfig, Supervisor};
use rust_init::RestartPolicy;
use rustix::system::{reboot, RebootCommand};
use std::time::Instant;

const SIGNAL_KEY: usize = 1;
const DEFAULT_MANIFEST_PATH: &str = "/etc/rust-init/services.toml";

/// The spec's built-in core services (§3a): seat-manager first,
/// compositor after it.
fn default_services() -> Vec<ServiceConfig> {
    vec![
        ServiceConfig {
            name: "seat-manager".to_string(),
            exec: "/bin/seatd".to_string(),
            args: vec!["-g".to_string(), "video".to_string()],
            restart: RestartPolicy::Always,
            after: vec![],
            ready_socket: None,
            capabilities: vec![],
        },
        ServiceConfig {
            name: "compositor".to_string(),
            exec: "/bin/my-compositor".to_string(),
            args: vec![],
            restart: RestartPolicy::OnFailure,
            after: vec!["seat-manager".to_string()],
            ready_socket: None,
            capabilities: vec![],
        },
    ]
}

/// Load services: `--manifest <path>` wins; otherwise
/// `/etc/rust-init/services.toml` if it exists and parses; otherwise
/// the built-in defaults. A bad manifest never kills PID 1 — it logs
/// and falls back to the defaults. Returns the configs plus the
/// manifest's top-level `seat_socket`, when it sets one (the
/// `--seat-socket` flag overrides that).
fn load_services(manifest_path: Option<&str>) -> (Vec<ServiceConfig>, Option<String>) {
    let path = manifest_path.unwrap_or(DEFAULT_MANIFEST_PATH);
    match Manifest::from_file(path) {
        Ok(manifest) => {
            println!(
                "[init] Loaded {} service(s) from {path}",
                manifest.service.len()
            );
            (
                manifest.service.iter().map(ServiceConfig::from).collect(),
                manifest.seat_socket.clone(),
            )
        }
        Err(e) => {
            if manifest_path.is_some() {
                eprintln!("[init] Cannot load manifest {path}: {e}; using built-in services.");
            }
            (default_services(), None)
        }
    }
}

/// Minimal argument parsing: `--manifest <path>`, `--socket <path>`,
/// `--seat-socket <path>` and `--no-mount`. `--no-mount` skips the
/// Stage 0 mounts (for smoke-testing the binary on a dev host, where
/// mounting would stack mounts on the live /proc, /sys, /dev, /tmp).
/// `--socket` overrides the initctl socket path (default
/// `/run/rust-init.sock`); `--seat-socket` overrides the seat daemon
/// socket the supervisor asks for `SeatAccess` fds (default
/// `/run/seat.sock`, or the manifest's top-level `seat_socket`);
/// the tests point both at a temp dir.
fn parse_args() -> (Option<String>, bool, Option<String>, Option<String>) {
    let mut manifest_path = None;
    let mut no_mount = false;
    let mut socket_path = None;
    let mut seat_socket_path = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--manifest" => manifest_path = args.next(),
            "--socket" => socket_path = args.next(),
            "--seat-socket" => seat_socket_path = args.next(),
            "--no-mount" => no_mount = true,
            other => eprintln!("[init] Ignoring unknown argument: {other}"),
        }
    }
    (manifest_path, no_mount, socket_path, seat_socket_path)
}

/// PID 1 entry: mount virtual filesystems, load the service manifest,
/// spawn and supervise the session services (seat, compositor,
/// launcher), and serve the initctl socket.
/// Headless itself; it starts every UI process.
fn main() {
    println!("[init] Booting Rust RISC-V PID 1...");

    // Step 1: Mount /proc, /sys, /dev, /tmp.
    let (manifest_path, no_mount, socket_path, seat_socket_flag) = parse_args();
    if !no_mount {
        mount_virtual_filesystems();
    }

    // Step 2: Set up signalfd + epoll.
    let sig_fd = setup_signalfd().expect("Fatal: could not create signalfd");
    let poller = Poller::new().expect("Fatal: could not create poller");
    unsafe {
        poller
            .add(&sig_fd, Event::readable(SIGNAL_KEY))
            .expect("Fatal: failed to register signalfd with poller");
    }

    // Step 2b: Bind the initctl control socket. A failure here is a
    // warning, never fatal: PID 1 must not die over its control
    // socket (spec Part 2: never panic in PID 1). The server runs
    // without it; initctl just cannot connect.
    let socket_path = socket_path.unwrap_or_else(|| DEFAULT_SOCKET_PATH.to_string());
    let mut control = match ControlServer::bind(&socket_path) {
        Ok(server) => {
            if let Err(e) = server.register(&poller) {
                eprintln!("[init] Warning: failed to register initctl socket: {e}");
                None
            } else {
                println!("[init] initctl socket: {socket_path}");
                Some(server)
            }
        }
        Err(e) => {
            eprintln!("[init] Warning: could not bind initctl socket {socket_path}: {e}");
            None
        }
    };

    // Step 3: Load and spawn core services. The seat socket comes
    // from the manifest's top-level `seat_socket` when it sets one;
    // the `--seat-socket` flag overrides that (default
    // `/run/seat.sock` either way).
    let (services, manifest_seat_socket) = load_services(manifest_path.as_deref());
    let mut supervisor = Supervisor::new(services);
    if let Some(socket) = manifest_seat_socket {
        supervisor.set_seat_socket(&socket);
    }
    if let Some(socket) = seat_socket_flag {
        supervisor.set_seat_socket(&socket);
    }
    supervisor.spawn_all();

    // Step 4: Enter the main supervision loop.
    let mut events = Events::new();
    let mut running = true;

    while running {
        events.clear();
        // Wait until a signal arrives, until the next delayed
        // restart is due, or until the next readiness re-check
        // while any service waits for a dependency — zero CPU
        // usage while idle.
        let timeout = supervisor
            .next_wake()
            .map(|d| d.saturating_duration_since(Instant::now()));
        if let Err(e) = poller.wait(&mut events, timeout) {
            eprintln!("[init] Poller wait error: {e:?}");
            continue;
        }

        for ev in events.iter() {
            if ev.key == SIGNAL_KEY {
                match read_signals(&sig_fd) {
                    Ok(signos) => {
                        for signo in signos {
                            match signal_action(signo) {
                                SignalAction::Reap => supervisor.reap_children(),
                                SignalAction::Shutdown => {
                                    println!("[init] Shutdown signal received...");
                                    running = false;
                                }
                                SignalAction::Ignore => {}
                            }
                        }
                    }
                    Err(e) => eprintln!("[init] signalfd read error: {e:?}"),
                }

                // Re-arm notification on the poller (add() is oneshot).
                let _ = poller.modify(&sig_fd, Event::readable(SIGNAL_KEY));
            } else if ev.key == CONTROL_LISTENER_KEY {
                if let Some(server) = control.as_mut() {
                    server.accept(&poller);
                }
            } else if let Some(server) = control.as_mut() {
                if server.is_connection(ev.key) {
                    server.service(&poller, ev.key, &ev, &mut supervisor);
                }
            }
        }

        // Delayed restarts whose deadline passed, and waiting
        // services whose dependencies have become ready —
        // including wakeups where only the timeout expired.
        supervisor.restart_due();
        supervisor.release_waiting();
    }

    // Step 5: Clean shutdown.
    println!("[init] Terminating services...");
    supervisor.shutdown();
    // Dropping the server unlinks the socket file.
    drop(control);

    // The spec powers off unconditionally. This binary only does so
    // when it really is PID 1, so a smoke test on a dev host can
    // never reboot the machine by accident.
    if std::process::id() == 1 {
        println!("[init] Powering off system.");
        let _ = reboot(RebootCommand::PowerOff);
    } else {
        eprintln!(
            "[init] Not PID 1 (pid {}), skipping reboot.",
            std::process::id()
        );
    }
}
