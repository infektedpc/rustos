//! Process spawning, reaping and restart (spec prototype §3a).
//!
//! `Supervisor` owns one [`ManagedService`] per configured service
//! plus a pid → service index map. The event loop (see `main.rs`)
//! calls [`Supervisor::reap_children`] when SIGCHLD arrives and
//! [`Supervisor::restart_due`] when a delayed restart's deadline
//! passes.
//!
//! Dependency ordering (spec Part 1 item 1, Part 2 Stage 1 →
//! Stage 2 → Stage 3): services spawn in topological order of
//! their `after` lists, and a service is only spawned once every
//! service in its `after` list is *ready* — running, and, if it
//! declares a `ready_socket`, with that socket path in existence.
//! A service whose dependencies are not ready waits (its
//! `waiting_on` names the blockers) instead of spawning; the
//! supervisor re-checks on every [`Supervisor::pump`] and on a
//! 250 ms poll while anything waits, so a dependency that becomes
//! ready releases its dependents promptly. Waiting never wedges
//! the supervisor: initctl keeps working and other services keep
//! running, and a periodic log line names what is blocked. A
//! manual `start` of a service whose dependencies are not ready
//! fails naming the blocker instead of queueing silently.
//!
//! One deliberate deviation from the spec prototype: the prototype
//! crash-loop protection blocks the whole loop with
//! `std::thread::sleep(1s)` inside the reap. That also blocks
//! SIGTERM handling for a second. Here a crash inside the crash
//! window schedules a *deadline* (`restart_at`) instead, and the
//! event loop waits on the poller with a timeout until that deadline
//! (`next_deadline`). Same 1-second delay, same trigger — the loop
//! stays responsive while waiting.

use crate::manifest::{dependency_order, Capability, RestartPolicy, ServiceManifest};
use crate::protocol::{
    Command as ProtoCommand, RequestMsg, Response, ResponseMsg, ServiceState, ServiceStatus,
    PROTOCOL_VERSION,
};
use crate::seat::{request_device_fd, DEFAULT_SEAT_SOCKET_PATH};
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use rustix::fd::OwnedFd;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{wait, WaitOptions, WaitStatus};
use std::collections::HashMap;
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// How long a service must live before its exit counts as a run
/// rather than a crash (spec: 1 second).
pub const DEFAULT_CRASH_WINDOW: Duration = Duration::from_secs(1);

/// How long to wait before restarting a service that crashed inside
/// the crash window (spec: 1 second).
pub const DEFAULT_CRASH_DELAY: Duration = Duration::from_secs(1);

/// How often the supervisor re-checks readiness while any service
/// is waiting for a dependency (a socket file appearing is not an
/// event the poller sees, so the loop wakes on this interval
/// instead of sleeping indefinitely). Only applies while something
/// waits — idle, the loop still sleeps until the next signal.
pub const DEFAULT_READINESS_POLL: Duration = Duration::from_millis(250);

/// How often the "waiting for dependencies" summary log line
/// repeats while services are blocked (a service logs once when it
/// first starts waiting; this throttles the repeat).
pub const WAIT_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// First fd number a passed capability lands on (spec Part 1 item
/// 3). The capability entries of a service that take an fd — both
/// `DeviceAccess` and `SeatAccess` — in manifest order, are passed
/// down at fds 3, 4, 5, ... — fds 0/1/2 stay stdio. `Other`
/// capabilities take no fd and do not consume a number.
pub const FIRST_CAPABILITY_FD: RawFd = 3;

/// Resolve every capability that takes an fd, in manifest order,
/// and return the fds in that order — the child receives them at
/// [`FIRST_CAPABILITY_FD`], `+1`, `+2`, ... `Other` capabilities
/// take no fd. `DeviceAccess` entries are opened read-write with
/// CLOEXEC: the originals close on exec, only the `dup2`'d targets
/// survive (see `spawn`). `SeatAccess` entries are fulfilled by
/// asking the seat daemon for the named device over
/// `seat_socket_path` (SCM_RIGHTS) — the daemon must be up and
/// serving the device, which is what the `after` + `ready_socket`
/// ordering is for. A `DeviceAccess` failure aborts the whole
/// list, naming the device — a missing device is a spawn failure,
/// never a panic and never PID 1's death. A `SeatAccess` failure
/// (down daemon, unknown/unavailable seat device) instead degrades
/// to a `/dev/null` placeholder fd, keeping capability fd
/// numbering stable; the service must degrade, not wedge boot.
fn open_capability_fds(
    capabilities: &[Capability],
    seat_socket_path: &str,
) -> Result<Vec<OwnedFd>, String> {
    let mut fds = Vec::new();
    for cap in capabilities {
        match cap {
            Capability::DeviceAccess(path) => {
                match rustix::fs::open(path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
                    Ok(fd) => fds.push(fd),
                    Err(e) => return Err(format!("cannot open device {path}: {e}")),
                }
            }
            Capability::SeatAccess(name) => match request_device_fd(seat_socket_path, name) {
                Ok(fd) => fds.push(fd),
                Err(e) => {
                    // Degrade, never stall the boot: a missing seat
                    // device (e.g. no /dev/dri/card0 because the
                    // kernel's DRM driver is a module the initramfs
                    // does not carry) must not block the service —
                    // and everything waiting on it — forever. Pass
                    // /dev/null as a placeholder so capability fd
                    // numbering stays stable; the service sees its
                    // device open fail and falls back (shell-host
                    // drops to mock scanout).
                    eprintln!(
                        "[init] warning: cannot get seat device '{name}' from {seat_socket_path}: {e}; passing /dev/null placeholder, service must degrade"
                    );
                    match rustix::fs::open("/dev/null", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
                        Ok(fd) => fds.push(fd),
                        Err(e2) => {
                            return Err(format!(
                                "cannot get seat device '{name}' from {seat_socket_path}: {e} (and /dev/null placeholder failed: {e2})"
                            ))
                        }
                    }
                }
            },
            Capability::Other(_) => {}
        }
    }
    Ok(fds)
}

/// A service to supervise: what to run and how to treat its exits.
/// The spec's `ServiceConfig` with owned strings instead of
/// `&'static str`, so manifests can be loaded from a file.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub name: String,
    pub exec: String,
    pub args: Vec<String>,
    pub restart: RestartPolicy,
    pub after: Vec<String>,
    /// Socket path whose existence marks this service ready once
    /// it is running (`None` = ready as soon as it runs). See
    /// [`Supervisor::is_ready`].
    pub ready_socket: Option<String>,
    pub capabilities: Vec<Capability>,
}

impl From<&ServiceManifest> for ServiceConfig {
    fn from(m: &ServiceManifest) -> Self {
        ServiceConfig {
            name: m.name.clone(),
            exec: m.exec.clone(),
            args: m.args.clone(),
            restart: m.restart,
            after: m.after.clone(),
            ready_socket: m.ready_socket.clone(),
            capabilities: m.capabilities.clone(),
        }
    }
}

/// One supervised service: its config, its running child (if any),
/// and the bookkeeping the restart policy needs.
pub struct ManagedService {
    pub config: ServiceConfig,
    pub child: Option<Child>,
    pub last_start: Option<Instant>,
    /// When set, the service is waiting out its crash-loop delay and
    /// must be respawned once this instant passes.
    pub restart_at: Option<Instant>,
    /// Dependencies this service is waiting on before it can spawn
    /// (empty when it is not waiting). Non-empty means the service
    /// has never spawned, or exited and is waiting to respawn, and
    /// at least one service in its `after` list is not ready.
    /// `initctl status` reports this list; it is also what the
    /// periodic "waiting for dependencies" log line names.
    pub waiting_on: Vec<String>,
    /// How many times this service has been spawned.
    pub restarts: u32,
    /// True when the operator stopped this service via initctl: the
    /// restart policy must not respawn it until it is started again.
    pub stopped: bool,
    /// How this service last exited, if it has exited
    /// ("exit code 1", "killed by signal 15", ...).
    pub last_exit: Option<String>,
    /// True when a one-shot service (`restart = "Never"`) has
    /// exited with code 0: its work is done, so dependents'
    /// `after` is satisfied even though no process is running
    /// (e.g. per-boot token provisioning before rust-services).
    /// A failed one-shot is NOT completed — dependents stay
    /// visibly blocked. Cleared on (re)spawn.
    pub completed: bool,
    /// Why the last spawn attempt failed, if it did ("cannot open
    /// device /dev/...: ...", "No such file or directory", ...).
    /// `start_service` hands this back so an operator — human or
    /// initctl — learns the reason instead of a generic failure.
    pub last_error: Option<String>,
}

/// Describe a `WaitStatus` the way a human (and `initctl status`)
/// would read it.
fn format_wait_status(status: WaitStatus) -> String {
    if status.exited() {
        match status.exit_status() {
            Some(code) => format!("exit code {code}"),
            None => "exited".to_string(),
        }
    } else if status.signaled() {
        match status.terminating_signal() {
            Some(sig) => format!("killed by signal {sig}"),
            None => "killed by signal".to_string(),
        }
    } else {
        "exited".to_string()
    }
}

/// The supervisor: all services plus the pid → service index map.
pub struct Supervisor {
    pub services: Vec<ManagedService>,
    pub pid_map: HashMap<i32, usize>,
    /// Spawn order: dependencies before dependents (topological
    /// sort of the `after` lists). [`Supervisor::spawn_all`] walks
    /// this, not manifest order.
    pub spawn_order: Vec<usize>,
    /// Seat daemon socket the supervisor asks for `SeatAccess`
    /// fds (default `/run/seat.sock`). Set from a manifest's
    /// top-level `seat_socket` field, or the `--seat-socket`
    /// flag on the `rust-init` binary.
    pub seat_socket_path: String,
    /// A service that dies sooner than this after starting is
    /// treated as crashing (default: 1 second, per the spec).
    pub crash_window: Duration,
    /// Delay before restarting a service that crashed (default: 1
    /// second, per the spec).
    pub crash_delay: Duration,
    /// How often to re-check readiness while any service is
    /// waiting for a dependency (default: 250 ms).
    pub readiness_poll_interval: Duration,
    /// When the "waiting for dependencies" summary log line last
    /// fired, for the [`WAIT_LOG_INTERVAL`] throttle.
    last_wait_log: Option<Instant>,
}

impl Supervisor {
    /// Build a supervisor for the given service configs. Nothing is
    /// spawned yet — call [`Supervisor::spawn_all`]. The spawn
    /// order is resolved here (topological sort); a graph that
    /// fails validation — only reachable by constructing configs
    /// directly, since manifest loads validate first — logs a
    /// warning and falls back to manifest order, and the
    /// dependency gate in [`Supervisor::try_spawn`] still applies
    /// (a service in a cycle simply waits, naming its blockers,
    /// and never wedges the supervisor).
    pub fn new(configs: Vec<ServiceConfig>) -> Self {
        let names: Vec<String> = configs.iter().map(|c| c.name.clone()).collect();
        let deps: Vec<Vec<String>> = configs.iter().map(|c| c.after.clone()).collect();
        let spawn_order = match dependency_order(&names, &deps) {
            Ok(order) => order,
            Err(e) => {
                eprintln!(
                    "[init] Warning: invalid dependency graph ({e}); spawning in manifest order"
                );
                (0..configs.len()).collect()
            }
        };
        Supervisor {
            services: configs
                .into_iter()
                .map(|config| ManagedService {
                    config,
                    child: None,
                    last_start: None,
                    restart_at: None,
                    waiting_on: Vec::new(),
                    restarts: 0,
                    stopped: false,
                    last_exit: None,
                    completed: false,
                    last_error: None,
                })
                .collect(),
            pid_map: HashMap::new(),
            spawn_order,
            seat_socket_path: DEFAULT_SEAT_SOCKET_PATH.to_string(),
            crash_window: DEFAULT_CRASH_WINDOW,
            crash_delay: DEFAULT_CRASH_DELAY,
            readiness_poll_interval: DEFAULT_READINESS_POLL,
            last_wait_log: None,
        }
    }

    /// Point the supervisor at a different seat daemon socket
    /// (the `--seat-socket` flag, or a test's temp socket).
    /// Overrides whatever a manifest set.
    pub fn set_seat_socket(&mut self, path: &str) {
        self.seat_socket_path = path.to_string();
    }

    /// Build a supervisor from a parsed manifest. The manifest
    /// load already validated the dependency graph, so the spawn
    /// order resolves cleanly. A manifest-level `seat_socket`
    /// field sets the seat socket the `SeatAccess` capabilities
    /// are fulfilled from (default `/run/seat.sock`).
    pub fn from_manifest(manifest: &crate::manifest::Manifest) -> Self {
        let mut supervisor = Self::new(manifest.service.iter().map(ServiceConfig::from).collect());
        if let Some(socket) = &manifest.seat_socket {
            supervisor.seat_socket_path = socket.clone();
        }
        supervisor
    }

    /// Spawn every service once, dependencies first. A service
    /// whose dependencies are not ready yet does not spawn — it
    /// waits, and [`Supervisor::release_waiting`] releases it when
    /// they become ready.
    pub fn spawn_all(&mut self) {
        for idx in self.spawn_order.clone() {
            self.try_spawn(idx);
        }
    }

    // -- Dependency ordering & readiness (spec Part 1 item 1) ------

    /// Whether a service is ready to be depended on: it is running
    /// and, if it declares a `ready_socket`, that socket path
    /// exists. A service that has exited is never ready, even if a
    /// stale socket file lingers — readiness is about the live
    /// process, not the leftover file. The one exception is a
    /// completed one-shot (`restart = "Never"`, exit code 0):
    /// its work product is the readiness (e.g. provisioned
    /// token files), and a declared `ready_socket` path must
    /// still exist.
    pub fn is_ready(&self, idx: usize) -> bool {
        let svc = &self.services[idx];
        // A one-shot is ready only when completed: while it is
        // still running its work product does not exist yet, so
        // dependents must keep waiting (provision -> services).
        if svc.config.restart == RestartPolicy::Never {
            if !svc.completed {
                return false;
            }
        } else if svc.child.is_none() {
            return false;
        }
        match &svc.config.ready_socket {
            None => true,
            Some(path) => Path::new(path).exists(),
        }
    }

    /// Names of `idx`'s `after` dependencies that are not ready
    /// right now. An `after` naming a service the supervisor does
    /// not know is reported as unready too — the supervisor never
    /// assumes a dependency it cannot see.
    pub fn unready_dependencies(&self, idx: usize) -> Vec<String> {
        let mut out = Vec::new();
        for dep_name in &self.services[idx].config.after {
            match self.find(dep_name) {
                None => out.push(dep_name.clone()),
                Some(dep) if !self.is_ready(dep) => out.push(dep_name.clone()),
                Some(_) => {}
            }
        }
        out
    }

    /// Human-readable reasons for `idx`'s unready dependencies,
    /// for log lines and error messages:
    /// `seat-manager (not running)`,
    /// `seat-manager (socket /run/seat.sock missing)`,
    /// `seat-manager (unknown service)`.
    fn describe_unready(&self, idx: usize) -> Vec<String> {
        let mut out = Vec::new();
        for dep_name in &self.services[idx].config.after {
            match self.find(dep_name) {
                None => out.push(format!("{dep_name} (unknown service)")),
                Some(dep) => {
                    let svc = &self.services[dep];
                    if svc.child.is_none() {
                        out.push(format!("{dep_name} (not running)"));
                    } else if let Some(sock) = &svc.config.ready_socket {
                        if !Path::new(sock).exists() {
                            out.push(format!("{dep_name} (socket {sock} missing)"));
                        }
                    }
                }
            }
        }
        out
    }

    /// Whether a service is waiting for dependencies to become
    /// ready before it can spawn.
    pub fn is_waiting(&self, idx: usize) -> bool {
        !self.services[idx].waiting_on.is_empty()
    }

    /// Try to spawn one service (by index), honouring its
    /// dependencies: if any service in its `after` list is not
    /// ready, the service waits instead — `waiting_on` records the
    /// blockers and a log line names them — and this returns
    /// `false`. Otherwise it spawns (via [`Supervisor::spawn`]) and
    /// returns whether the spawn succeeded. Waiting supersedes a
    /// pending crash-loop delay: if a dependency is down, the delay
    /// is moot — the service respawns when the dependency is ready
    /// again, and the crash window re-arms on that spawn.
    pub fn try_spawn(&mut self, idx: usize) -> bool {
        let unready = self.unready_dependencies(idx);
        if !unready.is_empty() {
            let first_wait = self.services[idx].waiting_on.is_empty();
            self.services[idx].waiting_on = unready;
            self.services[idx].restart_at = None;
            if first_wait {
                let name = self.services[idx].config.name.clone();
                let reasons = self.describe_unready(idx).join(", ");
                eprintln!("[init] {name} waiting for dependencies: {reasons}");
            }
            return false;
        }
        self.services[idx].waiting_on = Vec::new();
        self.spawn(idx);
        self.is_running(idx)
    }

    /// Release every waiting service whose dependencies have all
    /// become ready, and refresh the blocker lists of the ones
    /// still waiting. Also fires the periodic "waiting for
    /// dependencies" summary log (at most once per
    /// [`WAIT_LOG_INTERVAL`]). Call this from the event loop's
    /// steady state — it is what turns a socket file appearing
    /// into a spawned compositor. Operator-stopped services are
    /// never released here.
    pub fn release_waiting(&mut self) {
        // Walk in spawn order (dependencies first) so a service
        // released in this pass can release its own dependents in
        // the same pass, instead of waiting for the next poll.
        let waiting: Vec<usize> = self
            .spawn_order
            .iter()
            .copied()
            .filter(|&i| !self.services[i].waiting_on.is_empty() && !self.services[i].stopped)
            .collect();
        for idx in waiting {
            let unready = self.unready_dependencies(idx);
            if unready.is_empty() {
                self.services[idx].waiting_on = Vec::new();
                self.try_spawn(idx);
            } else {
                self.services[idx].waiting_on = unready;
            }
        }
        if self.services.iter().any(|s| !s.waiting_on.is_empty()) {
            let now = Instant::now();
            let due = self
                .last_wait_log
                .is_none_or(|t| now.duration_since(t) >= WAIT_LOG_INTERVAL);
            if due {
                self.last_wait_log = Some(now);
                let parts: Vec<String> = self
                    .services
                    .iter()
                    .filter(|s| !s.waiting_on.is_empty())
                    .map(|s| format!("{} <- {}", s.config.name, s.waiting_on.join(", ")))
                    .collect();
                eprintln!("[init] waiting for dependencies: {}", parts.join("; "));
            }
        }
    }

    /// Earliest instant the event loop must wake: the next
    /// delayed-restart deadline, or — while any service is waiting
    /// for a dependency — one readiness-poll interval from now, so
    /// a socket file appearing wakes the loop even though no
    /// signal or socket event fires for it. `None` when nothing is
    /// pending: the loop sleeps until the next signal.
    pub fn next_wake(&self) -> Option<Instant> {
        let mut wake = self.next_deadline();
        if self.services.iter().any(|s| !s.waiting_on.is_empty()) {
            let poll = Instant::now() + self.readiness_poll_interval;
            wake = Some(match wake {
                Some(d) => d.min(poll),
                None => poll,
            });
        }
        wake
    }

    /// Spawn one service (by index). A spawn failure is logged and
    /// the service stays down — PID 1 never dies over one bad
    /// service (spec Part 2: never panic in PID 1). That covers
    /// capability opens too: a missing device fails the spawn with
    /// the device path in the error, and the service stays down
    /// until an operator starts it with initctl.
    pub fn spawn(&mut self, idx: usize) {
        let (name, exec, args, capabilities) = {
            let c = &self.services[idx].config;
            (
                c.name.clone(),
                c.exec.clone(),
                c.args.clone(),
                c.capabilities.clone(),
            )
        };
        println!("[init] Starting service: {name}");
        // Resolve capability fds before forking (spec Part 1 item
        // 3): `DeviceAccess` entries are opened here, `SeatAccess`
        // entries are requested from the seat daemon over its
        // socket. Any failure aborts the spawn — the service stays
        // down. The seat request is a synchronous client exchange
        // in the spawn path (the daemon serves one client at a
        // time, sequentially, so it answers promptly); a down
        // daemon fails the spawn with the socket named, and the
        // `after` + `ready_socket` ordering is what keeps that
        // from happening in the normal case.
        let cap_fds = match open_capability_fds(&capabilities, &self.seat_socket_path) {
            Ok(fds) => fds,
            Err(e) => {
                eprintln!("[init] Failed to start {name}: {e}");
                let svc = &mut self.services[idx];
                svc.child = None;
                svc.restart_at = None;
                svc.last_error = Some(e);
                return;
            }
        };
        let mut cmd = Command::new(&exec);
        cmd.args(&args);
        // Children must not inherit the supervisor's blocked signal
        // mask: SIGCHLD/SIGTERM/SIGINT are blocked in PID 1 so
        // signalfd receives them, but a service that inherits the
        // mask can never be killed by SIGTERM — the signal just stays
        // pending, the service never dies, and no SIGCHLD is ever
        // delivered. Reset the mask to empty between fork and exec.
        // (The spec prototype has this latent bug: it spawns with no
        // mask reset, so its services would be unkillable by SIGTERM.)
        //
        // The same hook passes capability fds down: each resolved
        // fd is `dup2`'d onto fd 3, 4, 5, ... in manifest order.
        // The closure must own the fds (`pre_exec` requires
        // `'static`): after fork it dups them in the child, and the
        // parent's copies close when the `Command` is dropped after
        // `spawn()` returns.
        //
        // Two details matter. First, `dup2` is a no-op when source
        // and target are the same fd — and in that case it leaves
        // FD_CLOEXEC set, so the fd would close on exec. The
        // CLOEXEC flag is therefore cleared explicitly on every
        // target, whether or not a `dup2` happened. Second, the
        // sources do NOT arrive in ascending order: a `DeviceAccess`
        // open returns the lowest free fd, but a `SeatAccess` fd
        // arrives over a socket — the socket takes the lowest slot
        // while the exchange runs, so the received fd lands one
        // higher, and the next open takes the freed lowest slot.
        // Dup2'ing straight onto 3, 4, 5, ... could then clobber
        // a source another target still needs (the
        // mixed-capability test caught exactly that: the first
        // dup2 overwrote the second source, and the child read EOF
        // on fd 4). So every source is first copied to a safe fd
        // (>= 100, above every target) and the dup2s run from
        // those copies; the copies are CLOEXEC, so only the
        // targets survive exec.
        unsafe {
            cmd.pre_exec(move || {
                nix::sys::signal::SigSet::empty()
                    .thread_set_mask()
                    .map_err(std::io::Error::from)?;
                let mut safe: Vec<RawFd> = Vec::with_capacity(cap_fds.len());
                for fd in cap_fds.iter() {
                    let copy =
                        fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(100)).map_err(std::io::Error::from)?;
                    safe.push(copy);
                }
                for (i, &src) in safe.iter().enumerate() {
                    let target = FIRST_CAPABILITY_FD + i as RawFd;
                    if src != target {
                        // `dup2_raw` hands back ownership of the
                        // target fd; the fd must survive exec, so
                        // forget the wrapper instead of closing it.
                        let dup =
                            nix::unistd::dup2_raw(std::os::fd::BorrowedFd::borrow_raw(src), target)
                                .map_err(std::io::Error::from)?;
                        std::mem::forget(dup);
                    }
                    // `fcntl` needs an `AsFd`; borrow the target fd
                    // for the call (it is valid — `dup2` just made
                    // it — so the borrow is sound). This is inside
                    // the closure's `unsafe` block already.
                    let borrowed = std::os::fd::BorrowedFd::borrow_raw(target);
                    fcntl(borrowed, FcntlArg::F_SETFD(FdFlag::empty()))
                        .map_err(std::io::Error::from)?;
                }
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(child) => {
                println!("[init] {name} started (PID {})", child.id());
                self.pid_map.insert(child.id() as i32, idx);
                let svc = &mut self.services[idx];
                svc.child = Some(child);
                svc.last_start = Some(Instant::now());
                svc.restart_at = None;
                svc.restarts += 1;
                svc.last_error = None;
                svc.completed = false;
                // A (re)spawn clears the operator-stopped flag: this
                // service is running again by definition.
                svc.stopped = false;
            }
            Err(e) => {
                eprintln!("[init] Failed to start {name}: {e}");
                let svc = &mut self.services[idx];
                svc.child = None;
                svc.restart_at = None;
                svc.last_error = Some(e.to_string());
            }
        }
    }

    /// Pid of a service's running child, if it has one.
    pub fn child_pid(&self, idx: usize) -> Option<u32> {
        self.services[idx].child.as_ref().map(|c| c.id())
    }

    /// Whether a service currently has a running child.
    pub fn is_running(&self, idx: usize) -> bool {
        self.services[idx].child.is_some()
    }

    /// Whether a service is waiting out a crash-loop delay.
    pub fn restart_pending(&self, idx: usize) -> bool {
        self.services[idx].restart_at.is_some()
    }

    /// Earliest pending delayed-restart deadline, if any. The event
    /// loop uses this as its poller timeout so it wakes up in time
    /// to respawn.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.services.iter().filter_map(|s| s.restart_at).min()
    }

    /// Reap every exited child (`wait` with `WNOHANG`, looping until
    /// none are left). A reaped pid that belongs to a service goes
    /// through the restart policy; any other pid was an orphaned
    /// grandchild (e.g. a browser tab or terminal subshell) and is
    /// reaped silently (spec §3a).
    ///
    /// The spec calls `waitpid(None, NOHANG)` here, but rustix 0.38's
    /// `waitpid` drops the reaped pid from its return value and does
    /// not support the any-child case — its own docs say to use
    /// `wait` for that. So this uses `rustix::process::wait`, which
    /// returns `(Pid, WaitStatus)`.
    pub fn reap_children(&mut self) {
        loop {
            match wait(WaitOptions::NOHANG) {
                Ok(Some((pid, status))) => {
                    let raw = pid.as_raw_nonzero().get();
                    println!("[init] Reaped PID {raw} with status {status:?}");
                    if let Some(idx) = self.pid_map.remove(&raw) {
                        self.services[idx].child = None;
                        self.handle_exit(idx, status);
                    }
                }
                Ok(None) => break, // No more exited children right now.
                Err(e) => {
                    // ECHILD means no child processes exist at all, which is fine.
                    if e != Errno::CHILD {
                        eprintln!("[init] waitpid error: {e:?}");
                    }
                    break;
                }
            }
        }
    }

    /// Decide what a service's exit means under its restart policy.
    fn handle_exit(&mut self, idx: usize, status: WaitStatus) {
        let (name, policy, last_start) = {
            let svc = &self.services[idx];
            (svc.config.name.clone(), svc.config.restart, svc.last_start)
        };
        // Record how it died for `initctl status`, whatever happens next.
        self.services[idx].last_exit = Some(format_wait_status(status));
        // One-shot completion: restart=Never + exit 0 means the
        // work is done and dependents may proceed.
        if policy == RestartPolicy::Never && status.exited() && status.exit_status() == Some(0) {
            self.services[idx].completed = true;
            println!("[init] {name} completed (one-shot)");
        }
        // A service the operator stopped stays stopped: the policy
        // must not respawn it. (The stop path already removed it
        // from the pid map, so this is defense-in-depth.)
        if self.services[idx].stopped {
            return;
        }
        // rustix's WaitStatus is a status word with accessors, not
        // the spec's Exited/Signaled enum — same meaning.
        let failed = if status.exited() {
            status.exit_status().is_none_or(|code| code != 0)
        } else {
            // Signaled (stopped/continued cannot happen: we never
            // wait with WUNTRACED/WCONTINUED).
            status.signaled()
        };
        let should_restart = match policy {
            RestartPolicy::Always => true,
            RestartPolicy::OnFailure => failed,
            RestartPolicy::Never => false,
        };
        if !should_restart {
            return;
        }
        // Dependencies gate the respawn: if a dependency is not
        // ready (it died, or its socket is gone), this service
        // waits for it instead of respawning into a broken setup —
        // `release_waiting` respawns it when the dependency is
        // ready again.
        if !self.unready_dependencies(idx).is_empty() {
            self.try_spawn(idx);
            return;
        }
        // Crash-loop protection: a service that died inside the
        // crash window gets a delayed restart, not an immediate one.
        if let Some(started) = last_start {
            if started.elapsed() < self.crash_window {
                eprintln!("[init] {name} crashed too quickly, delaying restart...");
                self.services[idx].restart_at = Some(Instant::now() + self.crash_delay);
                return;
            }
        }
        self.spawn(idx);
    }

    /// Spawn every service whose crash-loop delay has expired.
    /// Operator-stopped services are never respawned here. A due
    /// service whose dependencies are not ready waits instead
    /// (via [`Supervisor::try_spawn`]).
    pub fn restart_due(&mut self) {
        let now = Instant::now();
        let due: Vec<usize> = self
            .services
            .iter()
            .enumerate()
            .filter(|(_, s)| s.child.is_none())
            .filter(|(_, s)| !s.stopped)
            .filter(|(_, s)| s.restart_at.is_some_and(|at| at <= now))
            .map(|(i, _)| i)
            .collect();
        for idx in due {
            self.try_spawn(idx);
        }
    }

    /// Reap exited children, spawn any due delayed restarts, and
    /// release any waiting services whose dependencies have become
    /// ready. One call for the event loop's steady state.
    pub fn pump(&mut self) {
        self.reap_children();
        self.restart_due();
        self.release_waiting();
    }

    /// Terminate every running service (SIGKILL, then wait so no
    /// zombie is left) and clear all pending restarts and waits.
    /// This is the shutdown path the tests exercise — the actual
    /// reboot syscall is the binary's job, after this returns.
    pub fn shutdown(&mut self) {
        for svc in &mut self.services {
            if let Some(child) = svc.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            svc.child = None;
            svc.restart_at = None;
            svc.waiting_on = Vec::new();
        }
        self.pid_map.clear();
    }

    // -- initctl control API (spec Part 1 item 4) -------------------

    /// Index of the service with this name, if one is configured.
    pub fn find(&self, name: &str) -> Option<usize> {
        self.services.iter().position(|s| s.config.name == name)
    }

    /// One service's status snapshot, for `initctl status`.
    /// `Waiting` covers both the crash-loop delay and waiting for
    /// dependencies — the two are told apart by `waiting_on`,
    /// which names the blockers (empty for a crash-loop wait).
    pub fn service_status(&self, idx: usize) -> ServiceStatus {
        let svc = &self.services[idx];
        let state = if svc.child.is_some() {
            ServiceState::Running
        } else if !svc.waiting_on.is_empty() || svc.restart_at.is_some() {
            ServiceState::Waiting
        } else {
            ServiceState::Stopped
        };
        ServiceStatus {
            name: svc.config.name.clone(),
            state,
            pid: svc.child.as_ref().map(|c| c.id()),
            // `restarts` counts spawns including the first; the
            // status reports respawns after that first start.
            restarts: svc.restarts.saturating_sub(1),
            last_exit: svc.last_exit.clone(),
            waiting_on: svc.waiting_on.clone(),
        }
    }

    /// Status snapshots for every service, in manifest order.
    pub fn all_status(&self) -> Vec<ServiceStatus> {
        (0..self.services.len())
            .map(|i| self.service_status(i))
            .collect()
    }

    /// Spawn a stopped service by name. Errors if there is no such
    /// service, if it is already running, or if the spawn fails. A
    /// manual start is synchronous and fails fast: if a dependency
    /// is not ready, this errors naming the blocker instead of
    /// queueing the service as waiting — start the dependency
    /// first, then this service. (Automatic supervision waits;
    /// manual commands do not.)
    pub fn start_service(&mut self, name: &str) -> Result<(), String> {
        let idx = self
            .find(name)
            .ok_or_else(|| format!("unknown service '{name}'"))?;
        if self.is_running(idx) {
            return Err(format!("service '{name}' is already running"));
        }
        let unready = self.describe_unready(idx);
        if !unready.is_empty() {
            return Err(format!(
                "service '{name}' cannot start: waiting for {}",
                unready.join(", ")
            ));
        }
        // A manual start cancels any pending crash-loop delay and
        // clears the operator-stopped flag before spawning.
        self.services[idx].restart_at = None;
        self.services[idx].waiting_on = Vec::new();
        self.services[idx].stopped = false;
        self.spawn(idx);
        if self.is_running(idx) {
            // A dependency that just became ready may have been
            // holding other services back — release them now
            // instead of waiting for the next poll.
            self.release_waiting();
            Ok(())
        } else {
            Err(self.services[idx]
                .last_error
                .clone()
                .unwrap_or_else(|| format!("failed to start service '{name}' (see init log)")))
        }
    }

    /// Terminate a running service by name and mark it stopped, so
    /// the restart policy does not respawn it. Errors if there is
    /// no such service or if it is not running. Cancelling a pending
    /// crash-loop delay counts as stopping it, and so does
    /// cancelling a pending wait for dependencies.
    ///
    /// Stopping a service does **not** stop its dependents: they
    /// keep running — they already hold their fds and handles, and
    /// killing them would be destructive and surprising. What
    /// changes is readiness: if a dependent exits while its
    /// dependency is down, it waits instead of respawning, and
    /// `release_waiting` brings it back when the dependency is
    /// ready again.
    pub fn stop_service(&mut self, name: &str) -> Result<(), String> {
        let idx = self
            .find(name)
            .ok_or_else(|| format!("unknown service '{name}'"))?;
        if self.services[idx].child.is_some() {
            // Take the child out, SIGKILL it, and wait synchronously
            // so no zombie is left. SIGKILL cannot be caught, so
            // the wait is bounded; a zombie child is reaped at once.
            let mut child = self.services[idx].child.take().unwrap();
            let pid = child.id();
            let _ = child.kill();
            let last_exit = child.wait().ok().map(|s| format!("{s}"));
            self.pid_map.remove(&(pid as i32));
            let svc = &mut self.services[idx];
            svc.child = None;
            svc.restart_at = None;
            svc.stopped = true;
            if let Some(exit) = last_exit {
                svc.last_exit = Some(exit);
            }
            println!("[init] Stopped service: {name}");
            Ok(())
        } else if self.services[idx].restart_at.is_some() {
            self.services[idx].restart_at = None;
            self.services[idx].stopped = true;
            println!("[init] Stopped service: {name} (was waiting to restart)");
            Ok(())
        } else if !self.services[idx].waiting_on.is_empty() {
            // Cancelling a wait for dependencies counts as
            // stopping: the service stays down until an operator
            // starts it again (and a manual start still requires
            // its dependencies to be ready).
            self.services[idx].waiting_on = Vec::new();
            self.services[idx].stopped = true;
            println!("[init] Stopped service: {name} (was waiting for dependencies)");
            Ok(())
        } else {
            Err(format!("service '{name}' is not running"))
        }
    }

    /// Stop (if running) then start a service by name. Restarting
    /// a stopped service just starts it. The start half is a manual
    /// start, so it still fails if a dependency is not ready.
    pub fn restart_service(&mut self, name: &str) -> Result<(), String> {
        let idx = self
            .find(name)
            .ok_or_else(|| format!("unknown service '{name}'"))?;
        if self.is_running(idx) || self.services[idx].restart_at.is_some() {
            self.stop_service(name)?;
        }
        self.start_service(name)
    }

    /// Answer one initctl request. A wrong protocol version, an
    /// unknown service, or a bad command all produce an `Err`
    /// reply — never a panic, never a crash.
    pub fn handle_command(&mut self, req: &RequestMsg) -> ResponseMsg {
        if req.version != PROTOCOL_VERSION {
            return ResponseMsg::err(format!(
                "unsupported protocol version {}, expected {PROTOCOL_VERSION}",
                req.version
            ));
        }
        let result = match &req.command {
            ProtoCommand::Start { name } => self.start_service(name).map(|_| Response::Ok),
            ProtoCommand::Stop { name } => self.stop_service(name).map(|_| Response::Ok),
            ProtoCommand::Restart { name } => self.restart_service(name).map(|_| Response::Ok),
            ProtoCommand::Status => Ok(Response::Status {
                services: self.all_status(),
            }),
        };
        match result {
            Ok(response) => ResponseMsg {
                version: PROTOCOL_VERSION,
                result: response,
            },
            Err(message) => ResponseMsg::err(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique temp path for this test process (same shape as
    /// tests/supervisor.rs::unique_path).
    fn unique_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rust-init-degrade-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn read_all(fd: &OwnedFd) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = rustix::io::read(fd, &mut buf).expect("capability fd is readable");
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    /// The 2026-12-17 boot stall, pinned: seat daemon unreachable
    /// (socket does not exist) must NOT abort the spawn. The
    /// service gets a /dev/null placeholder: reads EOF, writes
    /// succeed, exactly one fd comes back.
    #[test]
    fn seat_access_with_no_daemon_degrades_to_dev_null_placeholder() {
        let sock = unique_path("absent-seat.sock");
        let caps = vec![Capability::SeatAccess("gpu".to_string())];
        let fds = open_capability_fds(&caps, sock.to_str().unwrap())
            .expect("missing seat device degrades, never aborts the spawn");
        assert_eq!(fds.len(), 1, "placeholder keeps the fd count stable");
        assert_eq!(
            read_all(&fds[0]),
            b"",
            "placeholder reads as EOF (/dev/null)"
        );
        let written = rustix::io::write(&fds[0], b"frame").expect("placeholder is writable");
        assert_eq!(written, 5);
    }

    /// Degrade must not shift capability fd numbering: entries
    /// after a degraded SeatAccess land on the same numbers they
    /// would have had if the seat had served the device, and
    /// `Other` still consumes no number.
    #[test]
    fn degraded_seat_access_preserves_following_fd_order() {
        let sock = unique_path("absent-seat.sock");
        let device = unique_path("device");
        std::fs::write(&device, "real-device\n").unwrap();
        let caps = vec![
            Capability::SeatAccess("gpu".to_string()),
            Capability::DeviceAccess(device.to_str().unwrap().to_string()),
            Capability::Other("recorded-only".to_string()),
            Capability::SeatAccess("input0".to_string()),
        ];
        let fds = open_capability_fds(&caps, sock.to_str().unwrap())
            .expect("both seat entries degrade to placeholders");
        assert_eq!(fds.len(), 3, "Other takes no fd; placeholders take theirs");
        assert_eq!(read_all(&fds[0]), b"", "fd slot 0: gpu placeholder");
        assert_eq!(
            read_all(&fds[1]),
            b"real-device\n",
            "fd slot 1: the real device, unshifted by the degrade before it"
        );
        assert_eq!(read_all(&fds[2]), b"", "fd slot 2: input0 placeholder");
        let _ = std::fs::remove_file(&device);
    }

    /// The asymmetry is deliberate (merge plan open call 2,
    /// recommendation: keep): a directly-named DeviceAccess path
    /// that does not exist is a config error and still hard-fails,
    /// even when an earlier SeatAccess entry degraded fine. The
    /// whole list is discarded — no partial fd set reaches spawn.
    #[test]
    fn device_access_failure_still_aborts_the_whole_list() {
        let sock = unique_path("absent-seat.sock");
        let caps = vec![
            Capability::SeatAccess("gpu".to_string()),
            Capability::DeviceAccess("/nonexistent/rust-init-test-device".to_string()),
        ];
        let err = open_capability_fds(&caps, sock.to_str().unwrap())
            .expect_err("missing DeviceAccess path must still fail the spawn");
        assert!(
            err.contains("/nonexistent/rust-init-test-device"),
            "error names the missing device: {err}"
        );
    }

    #[test]
    fn no_fd_capabilities_resolve_to_no_fds() {
        let sock = unique_path("absent-seat.sock");
        let fds = open_capability_fds(&[], sock.to_str().unwrap()).unwrap();
        assert!(fds.is_empty());
        let caps = vec![Capability::Other("recorded-only".to_string())];
        let fds = open_capability_fds(&caps, sock.to_str().unwrap()).unwrap();
        assert!(fds.is_empty(), "Other never takes an fd, degraded or not");
    }
}
