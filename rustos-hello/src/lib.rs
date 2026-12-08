//! `rustos-hello` — the first RustOS userspace program.
//!
//! It runs in ring 3 as a real scheduled task: it prints a greeting
//! (a real `write` syscall from ring 3), prints its real pid (a
//! real `getpid`), sends one IPC message to the shell (a real
//! `msg_send` — the Batch 12 exchange proof), then loops yielding
//! (proving the timer preempts it like any other task) and exits
//! cleanly after [`EXIT_AFTER_RUNS`] runs (proving `exit` from
//! ring 3 terminates just that task).
//!
//! The program logic lives here, in the library, so host tests can
//! drive it through a [`MockBackend`]: no real syscall is ever
//! executed on the host. The freestanding entry point (`_start`,
//! panic handler, heap region) lives in `src/bin/hello.rs`.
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

extern crate alloc;

use rustos_libc::{default_backend, uprintln, Syscalls};
pub use rustos_libc::{FD_STDOUT, SYS_GETPID, SYS_MSG_SEND, SYS_WRITE, SYS_YIELD};

/// Pid of the shell, by boot order. x86 (Batch 13): idle 0,
/// worker 1, init 2, shell 3, hello 4. riscv64 (Phase 4): idle 0,
/// worker-a 1, worker-b 2, init 3, shell 4, hello 5 — the riscv
/// kernel runs two workers, so every userspace pid is one higher
/// than on x86, and hello's one IPC message must go to 4 there.
/// Init spawns the shell FIRST on both arches so the shell keeps
/// the pid hello sends to; spawning hello first would put hello
/// at that pid and it would message its own mailbox.
#[cfg(target_arch = "x86_64")]
pub const SHELL_PID: u32 = 3;
#[cfg(target_arch = "riscv64")]
pub const SHELL_PID: u32 = 4;

/// Exit (code 0) after this many runs: ~40 s of looping, then a
/// clean exit that proves `exit` from ring 3 terminates just this
/// task while the kernel keeps running.
pub const EXIT_AFTER_RUNS: u64 = 2000;

/// The program: greeting (with the real pid), then a silent yield
/// loop (no periodic prints — the screen stays quiet), then exit 0.
///
/// Returns the exit code [`rustos_libc::start`] passes to the
/// `exit` syscall. Never fails hard: a `getpid` error prints pid 0
/// (something is deeply wrong, but the program still proves the
/// write path), and a failed `yield` just spins until the timer
/// preempts it anyway.
pub fn run(sys: &mut Syscalls) -> i32 {
    let pid = sys.getpid().unwrap_or(0);
    uprintln!(sys, "hello from userspace (pid {})", pid);
    // Batch 12: one IPC message to the shell, sent once after the
    // greeting — the exchange proof. The message carries hello's
    // REAL pid (Batch 13: hello is pid 4 on x86, pid 5 on riscv64
    // — init took pid 2 there, pid 3 here), built from the
    // `getpid` above. A missing or full shell mailbox is a warning, not a failure: hello's job is
    // the yield loop, and the shell may not be up yet (or at all,
    // in a one-program boot).
    let msg = alloc::format!("hello from pid {}", pid);
    match sys.msg_send(SHELL_PID, msg.as_bytes()) {
        Ok(n) => uprintln!(sys, "hello: sent {} bytes to pid {}", n, SHELL_PID),
        Err(e) => uprintln!(sys, "hello: ipc send to pid {} failed: {}", SHELL_PID, e),
    }
    let mut runs: u64 = 0;
    loop {
        runs += 1;
        if runs >= EXIT_AFTER_RUNS {
            return 0;
        }
        let _ = sys.yield_now();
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
    use rustos_libc::{MockBackend, SYS_GETPID, SYS_WRITE, SYS_YIELD};

    /// Drive `run` through a mock and count the calls: one getpid,
    /// one greeting write, a yield per run, no periodic prints,
    /// and a clean return after [`EXIT_AFTER_RUNS`] runs.
    #[test]
    fn run_greets_yields_and_exits_cleanly() {
        let mut mock = MockBackend::new();
        // Writes report their full length, so the mock captures the
        // whole greeting and status lines. The first call is
        // getpid, so queue a 0 for it (pid 0 in the test).
        mock.default_return = 4096;
        mock.push_returns(&[0]);
        let mut sys = Syscalls::new(&mut mock);
        assert_eq!(run(&mut sys), 0);
        drop(sys);

        let calls = &mock.calls;
        assert!(!calls.is_empty());
        // First: getpid, then the greeting write.
        assert_eq!(calls[0].number, SYS_GETPID);
        assert_eq!(calls[1].number, SYS_WRITE);
        assert_eq!(calls[1].a0, FD_STDOUT);
        // Yields: one per run except the last (which returns first).
        assert_eq!(
            mock.calls_for(SYS_YIELD).len() as u64,
            EXIT_AFTER_RUNS - 1,
            "one yield per run except the exiting one"
        );
        // Lines in the captured output: the greeting + the IPC
        // line only — hello runs silently after that (no periodic
        // status lines; the screen stays quiet). (Do not count
        // write *calls*: uprintln! formats through core::fmt,
        // which issues one backend write per fragment, so one
        // line is several calls.)
        let out = String::from_utf8_lossy(&mock.output);
        assert_eq!(out.matches("hello from userspace").count(), 1);
        assert_eq!(out.matches("hello: run ").count(), 0);
        assert!(out.contains("hello from userspace (pid 0)"), "output: {out}");
    }

    #[test]
    fn run_sends_one_ipc_message_to_the_shell() {
        // Batch 12: after the greeting, hello sends one message
        // to pid 3 (the shell) — the exchange proof. The mock
        // records the (dst pid, payload). `uprintln!` is one
        // write per line, so the queued returns are consumed in
        // order: getpid (2), then the greeting write (default) —
        // the send itself answers the mock's default return
        // (4096), so the test pins the call, not the value (the
        // kernel returns the byte count).
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        mock.push_returns(&[2]); // getpid -> 2
        let mut sys = Syscalls::new(&mut mock);
        assert_eq!(run(&mut sys), 0);
        drop(sys);
        let sends = mock.calls_for(SYS_MSG_SEND);
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].a0, SHELL_PID as u64);
        assert_eq!(mock.ipc_sent, vec![(SHELL_PID, b"hello from pid 2".to_vec())]);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("hello from userspace (pid 2)"), "output: {out}");
        assert!(out.contains("hello: sent "), "output: {out}");
        assert!(out.contains(" bytes to pid 3"), "output: {out}");
    }

    #[test]
    fn run_message_carries_the_real_pid_not_a_literal() {
        // Batch 13: hello is pid 4 on a real boot (init took pid
        // 2), so the message must say "hello from pid 4" — the
        // old literal "hello from pid 2" would lie about the
        // sender, and the shell prints whatever it receives. The
        // greeting and the message both come from the same
        // `getpid`, so they agree.
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        mock.push_returns(&[4]); // getpid -> 4
        let mut sys = Syscalls::new(&mut mock);
        assert_eq!(run(&mut sys), 0);
        drop(sys);
        assert_eq!(mock.ipc_sent, vec![(SHELL_PID, b"hello from pid 4".to_vec())]);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(out.contains("hello from userspace (pid 4)"), "output: {out}");
        // The send's reported byte count is the mock's default
        // return (4096), not the payload length — the kernel
        // returns the byte count (16); pin the line, not the value.
        assert!(out.contains("hello: sent "), "output: {out}");
        assert!(out.contains(" bytes to pid 3"), "output: {out}");
    }

    #[test]
    fn run_survives_a_failed_ipc_send() {
        // A missing shell (-ESRCH) is a warning line, not a
        // failure: hello still runs its loop and exits cleanly.
        // Queued returns in order: getpid (2), then the greeting
        // write (-3 — a failed write is silent, so the greeting
        // never lands in the captured output), then the send
        // (-3, the warning).
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        mock.push_returns(&[2, -3, -3]);
        let mut sys = Syscalls::new(&mut mock);
        assert_eq!(run(&mut sys), 0);
        drop(sys);
        assert_eq!(mock.calls_for(SYS_MSG_SEND).len(), 1);
        let out = String::from_utf8_lossy(&mock.output);
        assert!(
            out.contains("hello: ipc send to pid 3 failed: ESRCH (3)"),
            "output: {out}"
        );
        assert_eq!(out.matches("hello: run ").count(), 0);
    }

    #[test]
    fn run_survives_a_failing_getpid() {
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        // First call (getpid) fails; everything else succeeds.
        mock.push_returns(&[-9]);
        let mut sys = Syscalls::new(&mut mock);
        assert_eq!(run(&mut sys), 0);
        drop(sys);
        assert!(String::from_utf8_lossy(&mock.output)
            .contains("hello from userspace (pid 0)"));
    }

    #[test]
    fn constants_are_sane() {
        assert_eq!(EXIT_AFTER_RUNS, 2000);
    }

    /// The kernel/`_start` handshake (see `src/bin/hello.rs` and
    /// `rustos_kernel::userspace`): the kernel writes a 16-byte
    /// [`StartInfo`] at the initial user `rsp` (`USER_STACK_TOP -
    /// 24` = 0x7fffe8, 8 mod 16) and `_start` reads it from
    /// `[rsp]`. This pins the layout both sides must agree on —
    /// heap base at offset 0, heap size at offset 8 — and the
    /// write/read round-trip through a fake stack.
    ///
    /// The layout is what broke on the 2026-11-22 live boot, in
    /// the other direction: `_start` was then a plain Rust
    /// function whose prologue moved `rsp` 0x28 first, so it read
    /// 40 bytes below the real `StartInfo` — `heap_size` came back
    /// as its own stack address and `heap_base` as garbage 0, and
    /// `Heap::new` wrote the free-list header at address 0
    /// (`#PF` error 0x6 at 0x400fc6). `_start` is naked now, so
    /// the read happens at the true entry `rsp`; this test keeps
    /// the layout half of the agreement pinned.
    #[test]
    fn start_info_layout_is_the_kernel_handshake() {
        use core::mem::{offset_of, size_of};
        use rustos_libc::StartInfo;

        assert_eq!(size_of::<StartInfo>(), 16);
        assert_eq!(offset_of!(StartInfo, heap_base), 0);
        assert_eq!(offset_of!(StartInfo, heap_size), 8);
        // The documented initial rsp: 8 mod 16, with the 16-byte
        // StartInfo below the stack top and 8 bytes of slack
        // above it.
        let rsp: u64 = 0x800000 - 24;
        assert_eq!(rsp, 0x7fffe8);
        assert_eq!(rsp % 16, 8);
        assert_eq!(rsp + 16, 0x7ffff8);
        assert!(rsp + 16 <= 0x800000);
        // Write it the way the kernel does (`ptr::write` at
        // [rsp]) and read it back the way `_start` does
        // (`[rsp]`, `[rsp + 8]`).
        let mut stack = [0u8; 32];
        let at = stack.as_mut_ptr();
        unsafe {
            core::ptr::write(
                at as *mut StartInfo,
                StartInfo::new(0x100_0000 as *mut u8, 0x10000),
            );
            let base = core::ptr::read(at as *const u64);
            let size = core::ptr::read(at.add(8) as *const u64);
            assert_eq!(base, 0x100_0000);
            assert_eq!(size, 0x10000);
        }
    }
}
