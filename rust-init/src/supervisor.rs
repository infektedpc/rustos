//! Process spawning, reaping and restart (spec prototype §3a).
//!
//! `Supervisor` owns one [`ManagedService`] per configured service
//! plus a pid → service index map. The event loop (see `main.rs`)
//! calls [`Supervisor::reap_children`] when SIGCHLD arrives and
//! [`Supervisor::restart_due`] when a delayed restart's deadline
//! passes.
//!
//! One deliberate deviation from the spec prototype: the prototype
//! crash-loop protection blocks the whole loop with
//! `std::thread::sleep(1s)` inside the reap. That also blocks
//! SIGTERM handling for a second. Here a crash inside the crash
//! window schedules a *deadline* (`restart_at`) instead, and the
//! event loop waits on the poller with a timeout until that deadline
//! (`next_deadline`). Same 1-second delay, same trigger — the loop
//! stays responsive while waiting.

use crate::manifest::{Capability, RestartPolicy, ServiceManifest};
use crate::protocol::{
    Command as ProtoCommand, RequestMsg, Response, ResponseMsg, ServiceState, ServiceStatus,
    PROTOCOL_VERSION,
};
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use rustix::fd::{AsRawFd, OwnedFd};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{wait, WaitOptions, WaitStatus};
use std::collections::HashMap;
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// How long a service must live before its exit counts as a run
/// rather than a crash (spec: 1 second).
pub const DEFAULT_CRASH_WINDOW: Duration = Duration::from_secs(1);

/// How long to wait before restarting a service that crashed inside
/// the crash window (spec: 1 second).
pub const DEFAULT_CRASH_DELAY: Duration = Duration::from_secs(1);

/// First fd number a passed capability lands on (spec Part 1 item
/// 3). The `DeviceAccess` entries of a service, in manifest order,
/// are passed down at fds 3, 4, 5, ... — fds 0/1/2 stay stdio.
/// `Other` capabilities take no fd and do not consume a number.
pub const FIRST_CAPABILITY_FD: RawFd = 3;

/// Open every `DeviceAccess` capability, in manifest order, and
/// return the fds in that order — the child receives them at
/// [`FIRST_CAPABILITY_FD`], `+1`, `+2`, ... `Other` capabilities
/// take no fd. Devices are opened read-write with CLOEXEC: the
/// originals close on exec, only the `dup2`'d targets survive (see
/// `spawn`). The first open failure aborts the whole list, naming
/// the device — a missing device is a spawn failure, never a panic
/// and never PID 1's death.
fn open_capability_fds(capabilities: &[Capability]) -> Result<Vec<OwnedFd>, String> {
    let mut fds = Vec::new();
    for cap in capabilities {
        if let Capability::DeviceAccess(path) = cap {
            match rustix::fs::open(path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
                Ok(fd) => fds.push(fd),
                Err(e) => return Err(format!("cannot open device {path}: {e}")),
            }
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
    /// How many times this service has been spawned.
    pub restarts: u32,
    /// True when the operator stopped this service via initctl: the
    /// restart policy must not respawn it until it is started again.
    pub stopped: bool,
    /// How this service last exited, if it has exited
    /// ("exit code 1", "killed by signal 15", ...).
    pub last_exit: Option<String>,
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
    /// A service that dies sooner than this after starting is
    /// treated as crashing (default: 1 second, per the spec).
    pub crash_window: Duration,
    /// Delay before restarting a service that crashed (default: 1
    /// second, per the spec).
    pub crash_delay: Duration,
}

impl Supervisor {
    /// Build a supervisor for the given service configs. Nothing is
    /// spawned yet — call [`Supervisor::spawn_all`].
    pub fn new(configs: Vec<ServiceConfig>) -> Self {
        Supervisor {
            services: configs
                .into_iter()
                .map(|config| ManagedService {
                    config,
                    child: None,
                    last_start: None,
                    restart_at: None,
                    restarts: 0,
                    stopped: false,
                    last_exit: None,
                    last_error: None,
                })
                .collect(),
            pid_map: HashMap::new(),
            crash_window: DEFAULT_CRASH_WINDOW,
            crash_delay: DEFAULT_CRASH_DELAY,
        }
    }

    /// Build a supervisor from a parsed manifest.
    pub fn from_manifest(manifest: &crate::manifest::Manifest) -> Self {
        Self::new(manifest.service.iter().map(ServiceConfig::from).collect())
    }

    /// Spawn every service once.
    pub fn spawn_all(&mut self) {
        for idx in 0..self.services.len() {
            self.spawn(idx);
        }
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
        // Open capability devices before forking (spec Part 1 item
        // 3). Any failure aborts the spawn — the service stays down.
        let cap_fds = match open_capability_fds(&capabilities) {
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
        // The same hook passes capability fds down: each opened
        // device is `dup2`'d onto fd 3, 4, 5, ... in manifest
        // order. The closure must own the fds (`pre_exec` requires
        // `'static`): after fork it dups them in the child, and the
        // parent's copies close when the `Command` is dropped after
        // `spawn()` returns.
        //
        // Two details matter. First, `dup2` is a no-op when source
        // and target are the same fd — and in that case it leaves
        // FD_CLOEXEC set, so the fd would close on exec. The
        // CLOEXEC flag is therefore cleared explicitly on every
        // target, whether or not a `dup2` happened. Second, the
        // dups run in ascending target order: the sources are the
        // lowest free fds in ascending order too, so no `dup2` can
        // ever clobber a source another one still needs.
        unsafe {
            cmd.pre_exec(move || {
                nix::sys::signal::SigSet::empty()
                    .thread_set_mask()
                    .map_err(std::io::Error::from)?;
                for (i, fd) in cap_fds.iter().enumerate() {
                    let target = FIRST_CAPABILITY_FD + i as RawFd;
                    let src = fd.as_raw_fd();
                    if src != target {
                        // `dup2_raw` hands back ownership of the
                        // target fd; the fd must survive exec, so
                        // forget the wrapper instead of closing it.
                        let dup =
                            nix::unistd::dup2_raw(fd, target).map_err(std::io::Error::from)?;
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
    /// Operator-stopped services are never respawned here.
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
            self.spawn(idx);
        }
    }

    /// Reap exited children, then spawn any due delayed restarts.
    /// One call for the event loop's steady state.
    pub fn pump(&mut self) {
        self.reap_children();
        self.restart_due();
    }

    /// Terminate every running service (SIGKILL, then wait so no
    /// zombie is left) and clear all pending restarts. This is the
    /// shutdown path the tests exercise — the actual reboot syscall
    /// is the binary's job, after this returns.
    pub fn shutdown(&mut self) {
        for svc in &mut self.services {
            if let Some(child) = svc.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            svc.child = None;
            svc.restart_at = None;
        }
        self.pid_map.clear();
    }

    // -- initctl control API (spec Part 1 item 4) -------------------

    /// Index of the service with this name, if one is configured.
    pub fn find(&self, name: &str) -> Option<usize> {
        self.services.iter().position(|s| s.config.name == name)
    }

    /// One service's status snapshot, for `initctl status`.
    pub fn service_status(&self, idx: usize) -> ServiceStatus {
        let svc = &self.services[idx];
        let state = if svc.child.is_some() {
            ServiceState::Running
        } else if svc.restart_at.is_some() {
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
        }
    }

    /// Status snapshots for every service, in manifest order.
    pub fn all_status(&self) -> Vec<ServiceStatus> {
        (0..self.services.len())
            .map(|i| self.service_status(i))
            .collect()
    }

    /// Spawn a stopped service by name. Errors if there is no such
    /// service, if it is already running, or if the spawn fails.
    pub fn start_service(&mut self, name: &str) -> Result<(), String> {
        let idx = self
            .find(name)
            .ok_or_else(|| format!("unknown service '{name}'"))?;
        if self.is_running(idx) {
            return Err(format!("service '{name}' is already running"));
        }
        // A manual start cancels any pending crash-loop delay and
        // clears the operator-stopped flag before spawning.
        self.services[idx].restart_at = None;
        self.services[idx].stopped = false;
        self.spawn(idx);
        if self.is_running(idx) {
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
    /// crash-loop delay counts as stopping it.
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
        } else {
            Err(format!("service '{name}' is not running"))
        }
    }

    /// Stop (if running) then start a service by name. Restarting
    /// a stopped service just starts it.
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
