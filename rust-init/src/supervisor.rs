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
use rustix::io::Errno;
use rustix::process::{wait, WaitOptions, WaitStatus};
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// How long a service must live before its exit counts as a run
/// rather than a crash (spec: 1 second).
pub const DEFAULT_CRASH_WINDOW: Duration = Duration::from_secs(1);

/// How long to wait before restarting a service that crashed inside
/// the crash window (spec: 1 second).
pub const DEFAULT_CRASH_DELAY: Duration = Duration::from_secs(1);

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
    /// service (spec Part 2: never panic in PID 1).
    pub fn spawn(&mut self, idx: usize) {
        let (name, exec, args) = {
            let c = &self.services[idx].config;
            (c.name.clone(), c.exec.clone(), c.args.clone())
        };
        println!("[init] Starting service: {name}");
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
        unsafe {
            cmd.pre_exec(|| {
                nix::sys::signal::SigSet::empty()
                    .thread_set_mask()
                    .map_err(std::io::Error::from)?;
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
            }
            Err(e) => {
                eprintln!("[init] Failed to start {name}: {e}");
                let svc = &mut self.services[idx];
                svc.child = None;
                svc.restart_at = None;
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
    pub fn restart_due(&mut self) {
        let now = Instant::now();
        let due: Vec<usize> = self
            .services
            .iter()
            .enumerate()
            .filter(|(_, s)| s.child.is_none())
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
}
