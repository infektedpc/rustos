//! `rustos-init` — the RustOS userspace init / service manager (Batch 13).
//!
//! It runs in ring 3 as the first userspace program (pid 2): the
//! kernel loads it, and init starts everything else — the shell and
//! hello — through the `spawn` syscall, then supervises them until
//! the machine stops.
//!
//! ## Pid numbering (the Batch 12 exchange must survive)
//!
//! Boot order on x86 is idle 0, worker 1, **init 2**. On riscv64
//! (Phase 4) the kernel runs two workers, so it is idle 0,
//! worker-a 1, worker-b 2, **init 3**. Either way init spawns the
//! shell FIRST and hello second, so the shell takes the pid hello
//! sends its IPC message to (3 on x86, 4 on riscv64 — hello's
//! hardcoded `SHELL_PID` is cfg-gated to match) and hello takes
//! the next one (4 on x86, 5 on riscv64): the Batch 12 exchange
//! (`hello: sent 16 bytes to pid 3`, `ipc: hello from pid 4` on
//! x86; `... to pid 4`, `ipc: hello from pid 5` on riscv64) works
//! exactly as before, with hello's message now carrying its real
//! pid. Spawning hello first would put hello at the shell's pid
//! and hello would message its own mailbox.
//!
//! Nothing in this crate pins the numbers: the service table is
//! order-only, and the pids are recorded from the `spawn` results
//! — only hello's `SHELL_PID` and this documentation know the
//! boot order.
//!
//! ## Supervision: kernel exit notifications, not `wait`
//!
//! There is no `wait` yet (syscall 61 still answers `-ENOSYS`).
//! Instead the kernel sends init a mailbox message whenever a
//! user task exits or is killed by a fault (see
//! `rustos_kernel::interrupts::notify_init_of_exit`):
//!
//! ```text
//! exit <pid> <code>
//! ```
//!
//! Init blocks in `msg_recv` for those notifications — one
//! blocking call covers every child, and the Batch 12 block/wake
//! path (`scheduler_block_ipc` / `ipc_wake`) is what parks and
//! wakes it. A clean exit (code 0 — hello exits 0 after ~40 s by
//! design) is logged and NOT restarted. A fault (code -1) or a
//! non-zero exit is logged and the service is restarted, up to
//! [`MAX_RESTARTS`] times; after that init logs that the service
//! failed too often and leaves it down, so a service that faults
//! on every start cannot flood the serial log forever.
//!
//! ## What v1 does NOT do
//!
//! No config file or manifest (the service table is static), no
//! dependency ordering beyond the table order, no arguments to
//! spawned programs (the kernel ignores `argv` in v1), and no
//! supervision of init itself — if init dies, nothing restarts
//! it. Those are later batches.
//!
//! The program logic lives here, in the library, so host tests can
//! drive it through a [`MockBackend`]: no real syscall is ever
//! executed on the host. The freestanding entry point (`_start`,
//! panic handler, heap region) lives in `src/bin/init.rs`.
//!
//! The kernel hands the program its heap region on the initial user
//! stack (see `rustos_kernel::userspace`): `_start` reads the
//! [`StartInfo`] from `[rsp]` and calls
//! [`rustos_libc::start`], which installs the heap and runs
//! [`main`]. The program uses [`default_backend()`] — the `syscall`
//! instruction since Batch 11 wired the kernel's MSR entry
//! ([`Int80Backend`], the `int 0x80` trap, is the fallback behind
//! the `int80-backend` feature).

#![cfg_attr(not(test), no_std)]

use rustos_libc::{default_backend, uprintln, Syscalls};

/// Maximum restarts per service (v1 policy): after this many
/// abnormal deaths the service is left down and init says so.
/// Counts abnormal deaths only — a clean exit (code 0) never
/// restarts and never counts.
pub const MAX_RESTARTS: u32 = 5;

/// One supervised service: its program name, its current pid
/// (`None` while down or never started), and how many times init
/// has restarted it after an abnormal death.
#[derive(Debug, Clone, Copy)]
pub struct Service {
    pub name: &'static str,
    pub pid: Option<u32>,
    pub restarts: u32,
}

impl Service {
    pub const fn new(name: &'static str) -> Self {
        Service {
            name,
            pid: None,
            restarts: 0,
        }
    }
}

/// The static service table, in spawn order: the shell FIRST, then
/// hello, then the compositor, then the terminal LAST — the order is
/// load-bearing (see the module docs: hello sends its IPC message
/// to the shell's pid, so the shell must take that pid — 3 on x86,
/// 4 on riscv64 — and the compositor and terminal go last so they
/// do not shift the shell's or hello's pids: on riscv64 init is 3,
/// sh 4, hello 5, compositor 6, terminal 7).
pub fn services() -> [Service; 4] {
    [
        Service::new("sh"),
        Service::new("hello"),
        Service::new("compositor"),
        Service::new("terminal"),
    ]
}

/// Spawn every service in table order, recording each pid.
/// A failed spawn is a log line, not a failure: the service stays
/// down (there is no transient spawn failure — an unknown name or
/// a missing ELF stays unknown/missing on retry).
pub fn spawn_all(sys: &mut Syscalls, services: &mut [Service]) {
    for svc in services.iter_mut() {
        uprintln!(sys, "init: starting {}", svc.name);
        match sys.spawn(svc.name, &[svc.name]) {
            Ok(pid) => {
                svc.pid = Some(pid);
                uprintln!(sys, "init: {} pid {}", svc.name, pid);
            }
            Err(e) => uprintln!(sys, "init: failed to start {}: {}", svc.name, e),
        }
    }
}

/// Parse a kernel exit notification: `exit <pid> <code>`, exactly
/// three space-separated fields, no trailing data. Pure, so host
/// tests can pin it without a backend.
pub fn parse_exit_notification(msg: &[u8]) -> Option<(u32, i32)> {
    let text = core::str::from_utf8(msg).ok()?;
    let mut parts = text.split(' ');
    if parts.next()? != "exit" {
        return None;
    }
    let pid: u32 = parts.next()?.parse().ok()?;
    let code: i32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((pid, code))
}

/// Handle one kernel exit notification: find the service by pid
/// and supervise it — clean exit is logged and not restarted, an
/// abnormal death restarts it (up to [`MAX_RESTARTS`]).
pub fn handle_notification(sys: &mut Syscalls, services: &mut [Service], msg: &[u8]) {
    let Some((pid, code)) = parse_exit_notification(msg) else {
        let text = core::str::from_utf8(msg).unwrap_or("<not utf-8>");
        uprintln!(sys, "init: bad notification: {}", text);
        return;
    };
    let Some(svc) = services.iter_mut().find(|s| s.pid == Some(pid)) else {
        uprintln!(
            sys,
            "init: exit notice for unknown pid {} (code {})",
            pid, code
        );
        return;
    };
    if code == 0 {
        uprintln!(sys, "init: {} exited (code 0)", svc.name);
        svc.pid = None;
        return;
    }
    if svc.restarts >= MAX_RESTARTS {
        uprintln!(sys, "init: {} failed too often, not restarting", svc.name);
        svc.pid = None;
        return;
    }
    svc.restarts += 1;
    uprintln!(sys, "init: {} died (code {}), restarting", svc.name, code);
    match sys.spawn(svc.name, &[svc.name]) {
        Ok(new_pid) => {
            svc.pid = Some(new_pid);
            uprintln!(sys, "init: {} pid {}", svc.name, new_pid);
        }
        Err(e) => {
            uprintln!(sys, "init: failed to restart {}: {}", svc.name, e);
            svc.pid = None;
        }
    }
}

/// The program: announce itself, spawn the services, then block
/// in `msg_recv` for kernel exit notifications forever. Never
/// returns (a `msg_recv` error is a log line plus a yield — the
/// mailbox cannot go away while init lives, so the error path is
/// defensive only).
pub fn run(sys: &mut Syscalls) -> i32 {
    let pid = sys.getpid().unwrap_or(0);
    uprintln!(sys, "init: running as pid {}", pid);
    let mut services = services();
    spawn_all(sys, &mut services);
    uprintln!(sys, "init: supervising {} services", services.len());
    let mut buf = [0u8; rustos_ipc::MAX_MSG_LEN];
    loop {
        match sys.msg_recv(&mut buf) {
            Ok(n) => handle_notification(sys, &mut services, &buf[..n]),
            Err(e) => {
                uprintln!(sys, "init: msg_recv failed: {}", e);
                let _ = sys.yield_now();
            }
        }
    }
}

/// The program's `main`, as [`rustos_libc::start`] calls it: build
/// the syscall layer on the default backend ([`default_backend()`]) and run.
pub fn main() -> i32 {
    let mut backend = default_backend();
    let mut sys = Syscalls::new(&mut backend);
    run(&mut sys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustos_libc::MockBackend;

    #[test]
    fn spawn_all_spawns_shell_before_hello() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = services();
        spawn_all(&mut sys, &mut svcs);
        drop(sys);
        // Order is the contract: sh first so it takes pid 3,
        // hello second, the compositor third, the terminal last
        // (Desktop Phase 3 — it must not shift the shell's,
        // hello's, or compositor's pids).
        assert_eq!(
            mock.spawns,
            vec![
                (b"sh".to_vec(), vec![b"sh".to_vec()]),
                (b"hello".to_vec(), vec![b"hello".to_vec()]),
                (b"compositor".to_vec(), vec![b"compositor".to_vec()]),
                (b"terminal".to_vec(), vec![b"terminal".to_vec()]),
            ]
        );
        assert_eq!(svcs[0].pid, Some(4096));
        assert_eq!(svcs[1].pid, Some(4096));
        assert_eq!(svcs[2].pid, Some(4096));
        assert_eq!(svcs[3].pid, Some(4096));
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: starting sh"), "output: {out}");
        assert!(out.contains("init: sh pid 4096"), "output: {out}");
        assert!(out.contains("init: starting hello"), "output: {out}");
        assert!(out.contains("init: hello pid 4096"), "output: {out}");
        assert!(out.contains("init: starting compositor"), "output: {out}");
        assert!(out.contains("init: compositor pid 4096"), "output: {out}");
        assert!(out.contains("init: starting terminal"), "output: {out}");
        assert!(out.contains("init: terminal pid 4096"), "output: {out}");
        // And sh's line precedes hello's in the log, hello's
        // precedes the compositor's, and the compositor's
        // precedes the terminal's.
        assert!(
            out.find("init: starting sh").unwrap() < out.find("init: starting hello").unwrap()
        );
        assert!(
            out.find("init: starting hello").unwrap()
                < out.find("init: starting compositor").unwrap()
        );
        assert!(
            out.find("init: starting compositor").unwrap()
                < out.find("init: starting terminal").unwrap()
        );
    }

    #[test]
    fn spawn_all_survives_a_failed_spawn() {
        // Queued returns are consumed in call order by every call,
        // writes included — so queue generously: the first write
        // (4096) lands, then the sh spawn fails (-3), then the rest
        // default to 4096. Only the spawn's own value matters here.
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        mock.push_returns(&[4096, -3]);
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = services();
        spawn_all(&mut sys, &mut svcs);
        drop(sys);
        assert_eq!(svcs[0].pid, None);
        assert_eq!(svcs[1].pid, Some(4096));
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: failed to start sh: ESRCH (3)"), "output: {out}");
        assert!(out.contains("init: hello pid 4096"), "output: {out}");
    }

    #[test]
    fn parse_exit_notification_accepts_and_rejects() {
        assert_eq!(parse_exit_notification(b"exit 4 0"), Some((4, 0)));
        assert_eq!(parse_exit_notification(b"exit 3 -1"), Some((3, -1)));
        assert_eq!(parse_exit_notification(b"exit 4 12"), Some((4, 12)));
        assert_eq!(parse_exit_notification(b"exit 4"), None);
        assert_eq!(parse_exit_notification(b"exit 4 0 extra"), None);
        assert_eq!(parse_exit_notification(b"exited 4 0"), None);
        assert_eq!(parse_exit_notification(b"exit x 0"), None);
        assert_eq!(parse_exit_notification(b"exit 4 y"), None);
        assert_eq!(parse_exit_notification(b"exit  0"), None);
        assert_eq!(parse_exit_notification(b""), None);
        assert_eq!(parse_exit_notification(&[0xff, 0xfe]), None);
    }

    /// Services with known pids, as `run` would have them after
    /// `spawn_all`: sh 3, hello 4, compositor 5, terminal 6 (the
    /// x86 boot numbering; on riscv64 init is 3, so sh 4, hello 5,
    /// compositor 6, terminal 7).
    fn booted_services() -> [Service; 4] {
        let mut svcs = services();
        svcs[0].pid = Some(3);
        svcs[1].pid = Some(4);
        svcs[2].pid = Some(5);
        svcs[3].pid = Some(6);
        svcs
    }

    #[test]
    fn clean_exit_is_logged_not_restarted() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = booted_services();
        handle_notification(&mut sys, &mut svcs, b"exit 4 0");
        drop(sys);
        assert!(mock.spawns.is_empty());
        assert_eq!(svcs[1].pid, None);
        assert_eq!(svcs[1].restarts, 0);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: hello exited (code 0)"), "output: {out}");
    }

    #[test]
    fn fault_restarts_with_a_new_pid() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = booted_services();
        handle_notification(&mut sys, &mut svcs, b"exit 4 -1");
        drop(sys);
        assert_eq!(
            mock.spawns,
            vec![(b"hello".to_vec(), vec![b"hello".to_vec()])]
        );
        assert_eq!(svcs[1].pid, Some(4096));
        assert_eq!(svcs[1].restarts, 1);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: hello died (code -1), restarting"), "output: {out}");
        assert!(out.contains("init: hello pid 4096"), "output: {out}");
    }

    #[test]
    fn nonzero_exit_restarts_like_a_fault() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = booted_services();
        handle_notification(&mut sys, &mut svcs, b"exit 3 1");
        drop(sys);
        assert_eq!(mock.spawns.len(), 1);
        assert_eq!(mock.spawns[0].0, b"sh");
        assert_eq!(svcs[0].restarts, 1);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: sh died (code 1), restarting"), "output: {out}");
    }

    #[test]
    fn restart_cap_gives_up_after_five_restarts() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = booted_services();
        // Six faults: five restarts, then the give-up line. Each
        // restart reports pid 4096 (the mock's default), so every
        // notification after the first targets 4096.
        let msgs: [&[u8]; 6] = [
            b"exit 4 -1",
            b"exit 4096 -1",
            b"exit 4096 -1",
            b"exit 4096 -1",
            b"exit 4096 -1",
            b"exit 4096 -1",
        ];
        for msg in msgs {
            handle_notification(&mut sys, &mut svcs, msg);
        }
        drop(sys);
        assert_eq!(mock.spawns.len(), 5, "five restarts, then give up");
        assert_eq!(svcs[1].restarts, 5);
        assert_eq!(svcs[1].pid, None);
        let out = String::from_utf8_lossy(&mock.output);
        // Five "died ..., restarting" lines; the sixth death is the
        // give-up line (which also contains "restarting" inside
        // "not restarting", so count the full phrase, not the word).
        assert_eq!(out.matches("died (code -1), restarting").count(), 5, "output: {out}");
        assert!(out.contains("init: hello failed too often, not restarting"), "output: {out}");
    }

    #[test]
    fn unknown_pid_and_bad_notification_are_logged_not_restarted() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = booted_services();
        handle_notification(&mut sys, &mut svcs, b"exit 9 -1");
        handle_notification(&mut sys, &mut svcs, b"garbage");
        drop(sys);
        assert!(mock.spawns.is_empty());
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: exit notice for unknown pid 9 (code -1)"), "output: {out}");
        assert!(out.contains("init: bad notification: garbage"), "output: {out}");
    }

    #[test]
    fn failed_restart_leaves_the_service_down() {
        // The respawn itself fails (-ESRCH): init logs it and the
        // service stays down instead of looping on a dead name.
        // Queued returns in call order: the "died" write (4096),
        // then the spawn (-3), then the rest default.
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        mock.push_returns(&[4096, -3]);
        let mut sys = Syscalls::new(&mut mock);
        let mut svcs = booted_services();
        handle_notification(&mut sys, &mut svcs, b"exit 4 -1");
        drop(sys);
        assert_eq!(mock.spawns.len(), 1);
        assert_eq!(svcs[1].pid, None);
        assert_eq!(svcs[1].restarts, 1);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("init: failed to restart hello: ESRCH (3)"), "output: {out}");
    }
}
