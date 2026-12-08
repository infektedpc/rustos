//! Raw syscall layer for RustOS userspace.
//!
//! Syscall numbers and the error convention come from
//! `rustos-syscall` (the single source of truth, shared with
//! the kernel and `rustos-process` — Batch 12):
//!
//! | number | name   | signature |
//! |--------|--------|-----------|
//! | 0      | read   | `read(fd, buf, len)` |
//! | 1      | write  | `write(fd, buf, len)` |
//! | 2      | open   | `open(path, flags)` |
//! | 3      | close  | `close(fd)` |
//! | 24     | yield  | `yield()` |
//! | 39     | getpid | `getpid()` |
//! | 57     | spawn  | `spawn(path, argv_ptr, argc)` |
//! | 60     | exit   | `exit(code)` — never returns |
//! | 61     | wait   | `wait(pid)` |
//! | 1000   | uptime | `uptime()` -> ms since boot (RustOS-private) |
//! | 1001   | msg_send | `msg_send(dst_pid, buf, len)` (Batch 12) |
//! | 1002   | msg_recv | `msg_recv(buf, len)` — blocks (Batch 12) |
//! | 1003   | msg_try_recv | `msg_try_recv(buf, len)` — `-EAGAIN` (Batch 12) |
//! | 1004   | ping | `ping(target)` — ICMP echo RTT in ms (Phase 7) |
//! | 1005   | input_poll | `input_poll(buf, len)` — 1 when one input event was delivered, `-EAGAIN` when the queue is empty (Desktop Phase 1) |
//! | 1006   | fb_takeover | `fb_takeover()` — register this task as the compositor (Desktop Phase 2) |
//! | 1007   | fb_blit | `fb_blit(buf, len, packed_rect)` — copy a Bgr rect into the framebuffer and flush it (Desktop Phase 2) |
//! | 1008   | surface_submit | `surface_submit(id, packed_geom, buf)` — submit/update a relay surface (Desktop Phase 2) |
//! | 1009   | surface_destroy | `surface_destroy(id)` — destroy your own surface (Desktop Phase 2) |
//! | 1010   | surface_read | `surface_read(id, buf, len)` — compositor-only read of one surface (Desktop Phase 2) |
//! | 1011   | focus_set | `focus_set(pid)` — set the keyboard-focus pid, 0 clears it (Desktop Phase 3) |
//! | 1012   | task_list | `task_list(buf, len)` — fill `buf` with `TaskInfo` entries, returns the count (Desktop Phase 3) |
//!
//! The kernel returns a negative errno (`-9`, `-22`, `-38`, …) on
//! error; [`Error::from_raw`] turns that into a typed error and the
//! wrappers in [`crate::io`] never leak a raw negative number.
//!
//! The raw trap is behind the [`SyscallBackend`] trait so host tests
//! can run against [`MockBackend`] instead of executing a real
//! `syscall` instruction on the host. On real RustOS hardware the
//! [`RealBackend`] issues the x86_64 `syscall` instruction
//! (`rax` = number, `rdi`/`rsi`/`rdx` = a0/a1/a2, `rcx`/`r11`
//! clobbered, result in `rax`).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// Syscall numbers, fds, errnos, and names — re-exported from
/// `rustos-syscall`, the single source of truth shared with the
/// kernel and `rustos-process` (Batch 12). A second definition
/// here is how a drift silently breaks every userspace program.
pub use rustos_syscall::{
    pack_blit_rect, pack_surface_geom, surface_read_size, unpack_blit_rect, unpack_surface_geom,
    syscall_name, SurfaceHeader, ALL_SYSCALLS, DISPLAY_HEIGHT, DISPLAY_WIDTH, ERR_AGAIN,
    ERR_BADF, ERR_BUSY, ERR_FAULT, ERR_FBIG, ERR_HOSTUNREACH, ERR_INVAL, ERR_IO, ERR_ISDIR,
    ERR_MFILE, ERR_NOENT, ERR_NOSPC, ERR_NOSYS, ERR_NOTDIR, ERR_PERM, ERR_SRCH, ERR_TIMEDOUT,
    FB_BLIT_MAX_PIXELS, FD_STDERR, FD_STDIN, FD_STDOUT, INPUT_EVENT_LEN, INPUT_KIND_KEYBOARD,
    INPUT_KIND_MOUSE, INPUT_KIND_UNKNOWN, InputEvent, MAX_SURFACES, MAX_SURFACE_H,
    MAX_SURFACE_W, O_APPEND, O_CREAT, O_DIRECTORY, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY,
    SURFACE_HEADER_LEN, SYS_CLOSE, SYS_EXIT, SYS_FB_BLIT, SYS_FB_TAKEOVER, SYS_FOCUS_SET, SYS_GETPID,
    SYS_INPUT_POLL, SYS_MSG_RECV, SYS_MSG_SEND, SYS_MSG_TRY_RECV, SYS_OPEN, SYS_PING, SYS_READ,
    SYS_SPAWN, SYS_SURFACE_DESTROY, SYS_SURFACE_READ, SYS_SURFACE_SUBMIT, SYS_TASK_LIST, SYS_UPTIME, SYS_WAIT,
    SYS_WRITE, SYS_YIELD, TASK_INFO_LEN, TaskInfo,
};

/// A kernel error, as a positive errno number (Linux-compatible).
/// The kernel itself returns the negative of this value; see
/// [`Error::from_raw`] and [`Error::as_negative`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Error(pub i64);

impl Error {
    /// ENOENT: no such file or directory.
    pub const NOENT: Error = Error(2);
    /// ENOTDIR: not a directory (Batch 14).
    pub const NOTDIR: Error = Error(20);
    /// EISDIR: is a directory (Batch 14).
    pub const ISDIR: Error = Error(21);
    /// EMFILE: too many open files (Batch 14).
    pub const MFILE: Error = Error(24);
    /// EINTR: interrupted system call.
    pub const INTR: Error = Error(4);
    /// EIO: I/O error.
    pub const IO: Error = Error(5);
    /// EBADF: bad file descriptor.
    pub const BADF: Error = Error(9);
    /// EAGAIN: try again (would block).
    pub const AGAIN: Error = Error(11);
    /// ENOMEM: out of memory.
    pub const NOMEM: Error = Error(12);
    /// EFAULT: bad address.
    pub const FAULT: Error = Error(14);
    /// EINVAL: invalid argument.
    pub const INVAL: Error = Error(22);
    /// ENOSPC: no space left on device (Batch 15: the writable
    /// disk fs is the first path that can fill up).
    pub const NOSPC: Error = Error(28);
    /// EFBIG: file too large (Batch 15: a `write` past rustfs's
    /// 48 KiB per-file cap).
    pub const FBIG: Error = Error(27);
    /// ENOSYS: unknown syscall.
    pub const NOSYS: Error = Error(38);
    /// ETIMEDOUT: connection timed out (Phase 7: the ICMP echo
    /// request was never answered).
    pub const TIMEDOUT: Error = Error(110);
    /// EHOSTUNREACH: no route to host (Phase 7: the ARP request
    /// was never answered).
    pub const HOSTUNREACH: Error = Error(113);
    /// ECHILD: no child processes.
    pub const CHILD: Error = Error(10);
    /// EPERM: operation not permitted (Desktop Phase 2: a
    /// non-compositor calling `fb_blit` / `surface_read`, or a
    /// task touching another task's surface).
    pub const PERM: Error = Error(1);
    /// ESRCH: no such process (a `msg_send` to an unknown or dead
    /// pid — Batch 12).
    pub const SRCH: Error = Error(3);
    /// EBUSY: device or resource busy (Desktop Phase 2: a second
    /// task calling `fb_takeover` while a compositor is
    /// registered).
    pub const BUSY: Error = Error(16);
    /// ENAMETOOLONG: file name too long.
    pub const NAMETOOLONG: Error = Error(36);

    /// The errno number (positive).
    pub fn code(self) -> i64 {
        self.0
    }

    /// The value the kernel actually returns for this error.
    pub fn as_negative(self) -> i64 {
        -self.0
    }

    /// Build from a raw syscall return value: `Some` iff `ret < 0`.
    pub fn from_raw(ret: i64) -> Option<Error> {
        if ret < 0 {
            Some(Error(-ret))
        } else {
            None
        }
    }

    /// Short errno name, or `"EUNKNOWN"` for codes we have no name for.
    pub fn name(self) -> &'static str {
        match self.0 {
            1 => "EPERM",
            2 => "ENOENT",
            3 => "ESRCH",
            4 => "EINTR",
            5 => "EIO",
            9 => "EBADF",
            10 => "ECHILD",
            11 => "EAGAIN",
            12 => "ENOMEM",
            14 => "EFAULT",
            16 => "EBUSY",
            20 => "ENOTDIR",
            21 => "EISDIR",
            22 => "EINVAL",
            24 => "EMFILE",
            27 => "EFBIG",
            28 => "ENOSPC",
            36 => "ENAMETOOLONG",
            38 => "ENOSYS",
            110 => "ETIMEDOUT",
            113 => "EHOSTUNREACH",
            _ => "EUNKNOWN",
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({})", self.name(), self.0)
    }
}

impl core::error::Error for Error {}

/// `Result` with [`Error`] as the error type.
pub type Result<T> = core::result::Result<T, Error>;

/// Turn a raw syscall return into a `Result`: negative means error.
pub fn check(ret: i64) -> Result<i64> {
    match Error::from_raw(ret) {
        Some(e) => Err(e),
        None => Ok(ret),
    }
}

/// Something that can perform one raw syscall. This is the seam
/// that makes the whole crate host-testable: real programs use
/// [`RealBackend`], tests use [`MockBackend`].
pub trait SyscallBackend {
    /// Issue syscall `number` with register arguments `a0`, `a1`,
    /// `a2` and return the raw `rax` value (negative on error).
    fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64;
}

/// The real backend: the x86_64 `syscall` instruction.
///
/// `rax` = number, `rdi` = a0, `rsi` = a1, `rdx` = a2; the
/// instruction clobbers `rcx` and `r11`, result in `rax`.
/// On non-x86_64 targets there is no trap yet and every call
/// returns `ERR_NOSYS` (`-38`).
///
/// This is the default backend for real RustOS programs (see
/// [`default_backend()`]): the kernel wires the MSR entry
/// (`EFER.SCE`/`LSTAR`/`STAR`/`SFMASK` + `swapgs`) since Batch
/// 11, so the instruction lands in the kernel's fast stub instead
/// of `#UD`ing.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealBackend;

#[cfg(target_arch = "x86_64")]
fn raw_syscall(number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number as i64 => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    ret
}

#[cfg(not(target_arch = "x86_64"))]
fn raw_syscall(_number: u64, _a0: u64, _a1: u64, _a2: u64) -> i64 {
    Error::NOSYS.as_negative()
}

impl SyscallBackend for RealBackend {
    fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
        raw_syscall(number, a0, a1, a2)
    }
}

/// The `int 0x80` backend: the trap the RustOS kernel has served
/// since Batch 6 (vector 0x80, DPL 3 interrupt gate).
///
/// Same registers as [`RealBackend`] (`rax` = number, `rdi`/`rsi`/
/// `rdx` = a0/a1/a2, result in `rax`) — but unlike the `syscall`
/// instruction it clobbers no registers (the kernel stub saves
/// and restores all GPRs), so there are no `rcx`/`r11` clobbers
/// to declare. `int 0x80` needs no MSR entry: the CPU switches
/// to the kernel stack from `TSS.rsp[0]` on the trap, and the
/// gate is already DPL 3.
///
/// This is the fallback backend, not the default: enable the
/// `int80-backend` feature and [`default_backend()`] returns this
/// instead of [`RealBackend`]. The kernel serves both paths
/// through the same dispatcher, so a program linked either way
/// behaves identically — the fast path is just faster.
///
/// This is also the backend [`crate::start`] used to use to exit
/// (Batch 8–10): a program started through `start` had to be
/// able to exit through the kernel that actually existed, and
/// the MSR entry did not exist yet.
#[derive(Clone, Copy, Debug, Default)]
pub struct Int80Backend;

#[cfg(target_arch = "x86_64")]
fn raw_int80(number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "int 0x80",
            inlateout("rax") number as i64 => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            options(nostack, preserves_flags),
        );
    }
    ret
}

#[cfg(not(target_arch = "x86_64"))]
fn raw_int80(_number: u64, _a0: u64, _a1: u64, _a2: u64) -> i64 {
    Error::NOSYS.as_negative()
}

impl SyscallBackend for Int80Backend {
    fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
        raw_int80(number, a0, a1, a2)
    }
}

/// The `ecall` backend (Phase 3 of the RISC-V port): the trap a
/// RISC-V userspace program issues to reach the kernel.
///
/// `a7` = number, `a0`/`a1`/`a2` = args, result in `a0` — the
/// convention the kernel's trap frame already pins
/// (`rustos-kernel/src/arch/riscv64/frame.rs`: `a7` is `regs[17]`,
/// the args are `regs[10..16]`, the return goes back in
/// `regs[10]`). The kernel's trap entry saves and restores every
/// other register, so only `a0` changes across the call from the
/// program's point of view; there are no clobbers to declare.
///
/// On non-riscv64 targets there is no `ecall` to issue and every
/// call returns `ERR_NOSYS` (`-38`), the same fallback shape as
/// the other backends.
#[derive(Clone, Copy, Debug, Default)]
pub struct EcallBackend;

#[cfg(target_arch = "riscv64")]
fn raw_ecall(number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "ecall",
            inlateout("a0") a0 as i64 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a7") number,
            options(nostack),
        );
    }
    ret
}

#[cfg(not(target_arch = "riscv64"))]
fn raw_ecall(_number: u64, _a0: u64, _a1: u64, _a2: u64) -> i64 {
    Error::NOSYS.as_negative()
}

impl SyscallBackend for EcallBackend {
    fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
        raw_ecall(number, a0, a1, a2)
    }
}

/// The default backend for a real RustOS program: [`RealBackend`]
/// (the `syscall` instruction) since Batch 11, when the kernel
/// wired the MSR entry. Enable the `int80-backend` feature and
/// this returns [`Int80Backend`] instead — the kernel serves both
/// paths through the same dispatcher, so the choice is purely
/// which trap instruction the program issues. Programs should
/// call this, not construct either backend directly, so the
/// choice stays in one place.
#[cfg(all(feature = "int80-backend", not(target_arch = "riscv64")))]
pub fn default_backend() -> Int80Backend {
    Int80Backend
}
/// The default backend for a real RustOS program: [`RealBackend`]
/// (the `syscall` instruction) since Batch 11, when the kernel
/// wired the MSR entry. Enable the `int80-backend` feature and
/// this returns [`Int80Backend`] instead — the kernel serves both
/// paths through the same dispatcher, so the choice is purely
/// which trap instruction the program issues. Programs should
/// call this, not construct either backend directly, so the
/// choice stays in one place.
#[cfg(all(not(feature = "int80-backend"), not(target_arch = "riscv64")))]
pub fn default_backend() -> RealBackend {
    RealBackend
}
/// The default backend for a RISC-V RustOS program:
/// [`EcallBackend`] (Phase 3 of the RISC-V port). The
/// `int80-backend` feature is x86-only and is ignored here — there
/// is no `int 0x80` on RISC-V, and the kernel serves `ecall`
/// through the same dispatcher as the x86 entries, so the choice
/// stays in one place: programs call this, not a backend directly.
#[cfg(target_arch = "riscv64")]
pub fn default_backend() -> EcallBackend {
    EcallBackend
}

/// One recorded raw syscall: number + three arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyscallCall {
    pub number: u64,
    pub a0: u64,
    pub a1: u64,
    pub a2: u64,
}

impl SyscallCall {
    pub fn name(&self) -> &'static str {
        syscall_name(self.number)
    }
}

/// A mock backend for host tests: records every call, answers from
/// a scripted queue (or `default_return`), and — as a test aid —
/// captures the bytes of `write` calls to fds 1/2 into [`Self::output`],
/// the path of `open` calls into [`Self::open_paths`], and the path
/// and arguments of `spawn` calls into [`Self::spawns`], so tests can
/// assert on what a program passed without dereferencing pointers
/// that died with the caller's stack frame. IPC is captured the same
/// way: `msg_send` payloads land in [`Self::ipc_sent`], and
/// [`Self::push_ipc`] queues messages for `msg_recv` /
/// `msg_try_recv` to deliver (mirroring [`Self::stdin`] for reads).
pub struct MockBackend {
    /// Every call made, in order.
    pub calls: Vec<SyscallCall>,
    /// Bytes written to stdout/stderr via `SYS_WRITE`.
    pub output: Vec<u8>,
    /// Paths passed to `SYS_OPEN` (without the NUL terminator).
    pub open_paths: Vec<Vec<u8>>,
    /// `(path, argv)` passed to `SYS_SPAWN` (without NULs).
    pub spawns: Vec<(Vec<u8>, Vec<Vec<u8>>)>,
    /// `(dst_pid, payload)` passed to `SYS_MSG_SEND`.
    pub ipc_sent: Vec<(u32, Vec<u8>)>,
    /// Return value used when the scripted queue is empty.
    pub default_return: i64,
    returns: VecDeque<i64>,
    /// Bytes waiting on stdin, for `SYS_READ`. When non-empty a
    /// read delivers from here (up to `len`) and returns the count
    /// delivered, ignoring the scripted return for that call (the
    /// scripted value stays queued for the next non-read call).
    /// When empty a read behaves exactly as before: the scripted
    /// return (or `default_return`) comes back and nothing is
    /// written into the caller's buffer.
    pub stdin: VecDeque<u8>,
    /// Messages waiting in this task's mailbox, for `SYS_MSG_RECV`
    /// / `SYS_MSG_TRY_RECV`. When non-empty a receive delivers the
    /// oldest whole message (if it fits the caller's buffer) and
    /// returns its length, ignoring the scripted return — same
    /// rule as [`Self::stdin`]. When empty, a receive behaves
    /// exactly as before (scripted return, nothing written).
    pub ipc_inbox: VecDeque<Vec<u8>>,
    /// Queued returns for `SYS_OPEN` (Batch 14): when non-empty an
    /// open pops the front value as its fd (or negative errno)
    /// instead of the scripted/default return, so a test can make
    /// `open` fail while writes still answer `default_return`.
    /// Empty means the old behaviour (scripted return, path
    /// recorded in [`Self::open_paths`]).
    pub open_fds: VecDeque<i64>,
    /// Queued file reads for `SYS_READ` on fd != stdin (Batch 14):
    /// each entry is one `read` call's result — `Ok(chunk)` delivers
    /// the bytes (up to `len`, the rest stays queued for the next
    /// read) or `Err(errno)` returns the negative errno. Once a test
    /// has pushed any entry, file reads never touch the scripted
    /// queue: an empty queue is EOF (0), matching the kernel's
    /// streaming `read`. Tests that never push keep the old
    /// behaviour exactly (scripted return, nothing written).
    pub file_reads: VecDeque<core::result::Result<Vec<u8>, i64>>,
    /// True once a test has pushed a file read (see
    /// [`Self::file_reads`]): distinguishes "queue drained, EOF"
    /// from "never used, old behaviour".
    file_reads_active: bool,
}

impl MockBackend {
    pub fn new() -> Self {
        Self {
            calls: Vec::new(),
            output: Vec::new(),
            open_paths: Vec::new(),
            spawns: Vec::new(),
            ipc_sent: Vec::new(),
            default_return: 0,
            returns: VecDeque::new(),
            stdin: VecDeque::new(),
            ipc_inbox: VecDeque::new(),
            open_fds: VecDeque::new(),
            file_reads: VecDeque::new(),
            file_reads_active: false,
        }
    }

    /// Queue bytes for the next `SYS_READ` calls to deliver.
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.stdin.extend(bytes.iter().copied());
    }

    /// Queue one message for the next `SYS_MSG_RECV` /
    /// `SYS_MSG_TRY_RECV` calls to deliver.
    pub fn push_ipc(&mut self, msg: &[u8]) {
        self.ipc_inbox.push_back(msg.to_vec());
    }

    /// Queue one `SYS_OPEN` result: an fd (>= 3) or a negative
    /// errno. See [`Self::open_fds`].
    pub fn push_open_fd(&mut self, fd_or_errno: i64) {
        self.open_fds.push_back(fd_or_errno);
    }

    /// Queue one file-read chunk for the next `SYS_READ` on a
    /// file fd. See [`Self::file_reads`].
    pub fn push_file_read(&mut self, chunk: &[u8]) {
        self.file_reads_active = true;
        self.file_reads.push_back(Ok(chunk.to_vec()));
    }

    /// Queue one file-read error for the next `SYS_READ` on a file
    /// fd: `errno` is the negative value the kernel returns.
    pub fn push_file_read_error(&mut self, errno: i64) {
        self.file_reads_active = true;
        self.file_reads.push_back(Err(errno));
    }

    /// Queue one return value for the next call.
    pub fn push_return(&mut self, value: i64) {
        self.returns.push_back(value);
    }

    /// Queue several return values, in call order.
    pub fn push_returns(&mut self, values: &[i64]) {
        for v in values {
            self.returns.push_back(*v);
        }
    }

    /// The most recent call, if any.
    pub fn last_call(&self) -> Option<SyscallCall> {
        self.calls.last().copied()
    }

    /// All recorded calls with the given syscall number, in order.
    pub fn calls_for(&self, number: u64) -> Vec<SyscallCall> {
        self.calls
            .iter()
            .copied()
            .filter(|c| c.number == number)
            .collect()
    }

    /// Forget recorded calls and captured output (keeps the queue).
    pub fn clear(&mut self) {
        self.calls.clear();
        self.output.clear();
        self.open_paths.clear();
        self.spawns.clear();
        self.ipc_sent.clear();
        self.stdin.clear();
        self.ipc_inbox.clear();
        self.open_fds.clear();
        self.file_reads.clear();
        self.file_reads_active = false;
    }
}

/// Read a NUL-terminated string at `ptr` (at most `max` bytes),
/// returning the bytes before the NUL. Test-aid only.
fn read_cstr(ptr: u64, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if ptr == 0 {
        return out;
    }
    for i in 0..max {
        let b = unsafe { *(ptr as *const u8).add(i) };
        if b == 0 {
            break;
        }
        out.push(b);
    }
    out
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SyscallBackend for MockBackend {
    fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
        self.calls.push(SyscallCall {
            number,
            a0,
            a1,
            a2,
        });
        // Queued stdin takes precedence for a read: deliver the
        // bytes into the caller's buffer and report how many went
        // out. The scripted return is NOT consumed in that case —
        // it stays queued for the next call. An empty stdin queue
        // leaves the old behaviour untouched (scripted return,
        // nothing written into the buffer).
        if number == SYS_READ && a0 == FD_STDIN && !self.stdin.is_empty() {
            let n = (a2 as usize).min(self.stdin.len());
            let buf = unsafe { core::slice::from_raw_parts_mut(a1 as *mut u8, n) };
            for (i, slot) in buf.iter_mut().enumerate() {
                *slot = self.stdin[i];
            }
            self.stdin.drain(..n);
            return n as i64;
        }
        // Queued file reads take precedence for a read on a file
        // fd (Batch 14): deliver the front chunk (up to `len`,
        // the rest stays queued), or the queued errno. Once a
        // test has opted into the file model, a drained queue is
        // EOF (0) — the scripted queue is never consulted for
        // file reads, so a streaming `cat` terminates. Stdin and
        // untouched fds keep the old behaviour below.
        if number == SYS_READ && a0 != FD_STDIN && self.file_reads_active {
            match self.file_reads.pop_front() {
                Some(Ok(mut chunk)) => {
                    let n = (a2 as usize).min(chunk.len());
                    let buf = unsafe { core::slice::from_raw_parts_mut(a1 as *mut u8, n) };
                    buf.copy_from_slice(&chunk[..n]);
                    chunk.drain(..n);
                    if !chunk.is_empty() {
                        self.file_reads.push_front(Ok(chunk));
                    }
                    return n as i64;
                }
                Some(Err(e)) => return e,
                None => return 0,
            }
        }
        // Queued IPC messages take precedence for a receive:
        // deliver the oldest whole message when it fits the
        // caller's buffer (the kernel's whole-message rule — a
        // too-small buffer is `-EINVAL` and the message stays
        // queued), ignoring the scripted return for that call.
        // An empty inbox leaves the old behaviour untouched.
        if (number == SYS_MSG_RECV || number == SYS_MSG_TRY_RECV) && !self.ipc_inbox.is_empty()
        {
            let msg_len = self.ipc_inbox[0].len();
            if msg_len > a1 as usize {
                return ERR_INVAL;
            }
            let msg = self.ipc_inbox.pop_front().expect("inbox was non-empty");
            let buf = unsafe { core::slice::from_raw_parts_mut(a0 as *mut u8, msg.len()) };
            buf.copy_from_slice(&msg);
            return msg.len() as i64;
        }
        // A queued open result takes precedence for `SYS_OPEN`
        // only (Batch 14); every other call uses the scripted
        // queue as before, so a queued fd is never consumed by a
        // write that happens to come first.
        let ret = if number == SYS_OPEN {
            self.open_fds
                .pop_front()
                .or_else(|| self.returns.pop_front())
                .unwrap_or(self.default_return)
        } else {
            self.returns.pop_front().unwrap_or(self.default_return)
        };
        // Capture stdout/stderr writes so tests can read what the
        // program printed. `a1`/`a2` are a live pointer/length into
        // the caller's (host test) memory at this point, and only the
        // `ret` bytes the kernel reports as written count — a short
        // write delivers only its first `ret` bytes.
        if number == SYS_WRITE && (a0 == FD_STDOUT || a0 == FD_STDERR) && ret > 0 {
            let n = (ret as usize).min(a2 as usize);
            let bytes = unsafe { core::slice::from_raw_parts(a1 as *const u8, n) };
            self.output.extend_from_slice(bytes);
        }
        if number == SYS_OPEN {
            self.open_paths.push(read_cstr(a0, 256));
        }
        if number == SYS_SPAWN {
            let path = read_cstr(a0, 256);
            let mut args = Vec::new();
            let argc = a2 as usize;
            for i in 0..argc {
                let p = unsafe { *(a1 as *const u64).add(i) };
                args.push(read_cstr(p, 256));
            }
            self.spawns.push((path, args));
        }
        // Capture `msg_send` payloads so tests can assert on what
        // a program sent, and to whom — recorded regardless of the
        // return value, like `open`/`spawn` above.
        if number == SYS_MSG_SEND {
            let n = (a2 as usize).min(1024);
            let bytes = unsafe { core::slice::from_raw_parts(a1 as *const u8, n) };
            self.ipc_sent.push((a0 as u32, bytes.to_vec()));
        }
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_match_kernel_exactly() {
        assert_eq!(SYS_READ, 0);
        assert_eq!(SYS_WRITE, 1);
        assert_eq!(SYS_OPEN, 2);
        assert_eq!(SYS_CLOSE, 3);
        assert_eq!(SYS_YIELD, 24);
        assert_eq!(SYS_GETPID, 39);
        assert_eq!(SYS_SPAWN, 57);
        assert_eq!(SYS_EXIT, 60);
        assert_eq!(SYS_WAIT, 61);
        assert_eq!(SYS_UPTIME, 1000);
        // Batch 12: IPC takes the next three private slots.
        assert_eq!(SYS_MSG_SEND, 1001);
        assert_eq!(SYS_MSG_RECV, 1002);
        assert_eq!(SYS_MSG_TRY_RECV, 1003);
        // Phase 7 (RISC-V port): ping takes the next slot.
        assert_eq!(SYS_PING, 1004);
        // Desktop Phase 1: input_poll takes the next slot.
        assert_eq!(SYS_INPUT_POLL, 1005);
        // Desktop Phase 2: the compositor calls take the next
        // five slots.
        assert_eq!(SYS_FB_TAKEOVER, 1006);
        assert_eq!(SYS_FB_BLIT, 1007);
        assert_eq!(SYS_SURFACE_SUBMIT, 1008);
        assert_eq!(SYS_SURFACE_DESTROY, 1009);
        assert_eq!(SYS_SURFACE_READ, 1010);
        // Desktop Phase 3: focus + task list take the next two
        // slots.
        assert_eq!(SYS_FOCUS_SET, 1011);
        assert_eq!(SYS_TASK_LIST, 1012);
        assert_eq!(ALL_SYSCALLS.len(), 22);
        let mut prev = 0u64;
        for (i, (n, name)) in ALL_SYSCALLS.iter().enumerate() {
            assert_eq!(syscall_name(*n), *name);
            if i > 0 {
                assert!(*n > prev);
            }
            prev = *n;
        }
        assert_eq!(syscall_name(999), "unknown");
        assert_eq!(FD_STDIN, 0);
        assert_eq!(FD_STDOUT, 1);
        assert_eq!(FD_STDERR, 2);
    }

    #[test]
    fn error_from_raw_and_names() {
        assert_eq!(Error::from_raw(5), None);
        assert_eq!(Error::from_raw(0), None);
        assert_eq!(Error::from_raw(-9), Some(Error::BADF));
        assert_eq!(Error::from_raw(-38), Some(Error::NOSYS));
        assert_eq!(Error::BADF.as_negative(), -9);
        assert_eq!(Error::NOSYS.as_negative(), -38);
        assert_eq!(Error::BADF.name(), "EBADF");
        assert_eq!(Error::INVAL.name(), "EINVAL");
        assert_eq!(Error(1234).name(), "EUNKNOWN");
        assert_eq!(check(-22), Err(Error::INVAL));
        assert_eq!(check(7), Ok(7));
        // Batch 14: the file errors round-trip through the same
        // typed mapping the kernel's new errnos use.
        assert_eq!(Error::from_raw(ERR_NOENT), Some(Error::NOENT));
        assert_eq!(Error::from_raw(ERR_NOTDIR), Some(Error::NOTDIR));
        assert_eq!(Error::from_raw(ERR_ISDIR), Some(Error::ISDIR));
        assert_eq!(Error::from_raw(ERR_MFILE), Some(Error::MFILE));
        assert_eq!(Error::NOENT.name(), "ENOENT");
        assert_eq!(Error::NOTDIR.name(), "ENOTDIR");
        assert_eq!(Error::ISDIR.name(), "EISDIR");
        assert_eq!(Error::MFILE.name(), "EMFILE");
        // Phase 7: the ping errors round-trip the same way.
        assert_eq!(Error::from_raw(ERR_TIMEDOUT), Some(Error::TIMEDOUT));
        assert_eq!(Error::from_raw(ERR_HOSTUNREACH), Some(Error::HOSTUNREACH));
        assert_eq!(Error::TIMEDOUT.name(), "ETIMEDOUT");
        assert_eq!(Error::HOSTUNREACH.name(), "EHOSTUNREACH");
        assert_eq!(Error::TIMEDOUT.as_negative(), -110);
        assert_eq!(Error::HOSTUNREACH.as_negative(), -113);
        assert_eq!(O_DIRECTORY, 0o200000);
    }

    #[test]
    fn mock_records_calls_and_returns_scripted_values() {
        let mut m = MockBackend::new();
        m.push_returns(&[42, -9]);
        assert_eq!(m.syscall(SYS_GETPID, 0, 0, 0), 42);
        assert_eq!(m.syscall(SYS_CLOSE, 3, 0, 0), -9);
        assert_eq!(m.syscall(SYS_YIELD, 0, 0, 0), 0); // default_return
        assert_eq!(m.calls.len(), 3);
        assert_eq!(m.last_call().unwrap().number, SYS_YIELD);
        assert_eq!(m.calls_for(SYS_GETPID).len(), 1);
        assert_eq!(m.calls_for(SYS_GETPID)[0].a0, 0);
    }

    #[test]
    fn mock_captures_stdout_writes_open_paths_and_spawns() {
        let mut m = MockBackend::new();
        // Report full writes so the whole buffer is "delivered".
        m.default_return = 1024;
        let msg = b"hi";
        m.syscall(SYS_WRITE, FD_STDOUT, msg.as_ptr() as u64, msg.len() as u64);
        m.syscall(SYS_WRITE, FD_STDERR, msg.as_ptr() as u64, msg.len() as u64);
        assert_eq!(m.output, b"hihi");
        let path = b"/bin/hello\0";
        let argv = [b"hello\0".as_ptr() as u64, 0u64];
        m.syscall(
            SYS_SPAWN,
            path.as_ptr() as u64,
            argv.as_ptr() as u64,
            1,
        );
        assert_eq!(m.spawns.len(), 1);
        assert_eq!(m.spawns[0].0, b"/bin/hello");
        assert_eq!(m.spawns[0].1, vec![b"hello".to_vec()]);
        let p2 = b"/etc/passwd\0";
        m.syscall(SYS_OPEN, p2.as_ptr() as u64, 0, 0);
        assert_eq!(m.open_paths, vec![b"/etc/passwd".to_vec()]);
        m.clear();
        assert!(m.calls.is_empty()
            && m.output.is_empty()
            && m.open_paths.is_empty()
            && m.spawns.is_empty());
    }

    #[test]
    fn mock_file_reads_stream_chunks_then_eof() {
        // Batch 14: the file model — queued chunks stream out of
        // a file fd in order (a chunk bigger than the buffer is
        // split across reads), then the drained queue is EOF (0),
        // and a queued error comes back verbatim. Stdin keeps the
        // old behaviour throughout.
        let mut m = MockBackend::new();
        m.default_return = 4096;
        m.push_file_read(b"hello ");
        m.push_file_read(b"world");
        m.push_file_read_error(-9);
        let mut buf = [0u8; 4];
        let fd = 3u64;
        let mut out = Vec::new();
        for _ in 0..4 {
            let n = m.syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64);
            assert!(n >= 0);
            out.extend_from_slice(&buf[..n as usize]);
        }
        assert_eq!(out, b"hello world");
        // The queued error comes back verbatim once the chunks
        // drain — and only then is the queue EOF, staying EOF.
        assert_eq!(m.syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64), -9);
        assert_eq!(m.syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64), 0);
        assert_eq!(m.syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64), 0);
        // The queued error is only reached after the chunks drain:
        // re-queue it alone and it comes back at once.
        let mut m2 = MockBackend::new();
        m2.push_file_read_error(-9);
        assert_eq!(
            m2.syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64),
            -9
        );
        // And a test that never opts in keeps scripted returns.
        let mut m3 = MockBackend::new();
        m3.push_returns(&[5]);
        assert_eq!(
            m3.syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64),
            5
        );
    }

    #[test]
    fn mock_queued_open_fd_is_not_eaten_by_writes() {
        // Batch 14: an open queued to fail (-2) still fails even
        // when writes happen first — the queued fd is only
        // consumed by an open, never by another call.
        let mut m = MockBackend::new();
        m.default_return = 4096;
        m.push_open_fd(-2);
        let msg = b"prompt";
        assert_eq!(
            m.syscall(SYS_WRITE, FD_STDOUT, msg.as_ptr() as u64, msg.len() as u64),
            4096
        );
        let path = b"/nope\0";
        assert_eq!(m.syscall(SYS_OPEN, path.as_ptr() as u64, 0, 0), -2);
        assert_eq!(m.open_paths, vec![b"/nope".to_vec()]);
        // The next open falls back to the scripted/default return.
        m.push_open_fd(3);
        assert_eq!(m.syscall(SYS_OPEN, path.as_ptr() as u64, 0, 0), 3);
        assert_eq!(m.syscall(SYS_OPEN, path.as_ptr() as u64, 0, 0), 4096);
    }

    #[test]
    #[cfg(not(feature = "int80-backend"))]
    fn default_backend_is_real_backend() {
        // Batch 11: the default is the `syscall` instruction now
        // that the kernel wires the MSR entry. Compile-time pin:
        // `default_backend()` must return a RealBackend — a
        // function taking RealBackend accepts its result. (With
        // the `int80-backend` feature the function returns
        // Int80Backend and this test does not apply.)
        fn takes_real(_: RealBackend) {}
        takes_real(default_backend());
    }

    #[test]
    fn mock_ipc_send_is_captured_and_recv_delivers_queued_messages() {
        // `msg_send` records (dst pid, payload) regardless of the
        // return value; a queued message is delivered whole by
        // `msg_recv`/`msg_try_recv`, ignoring the scripted return.
        let mut m = MockBackend::new();
        // Two scripted -ESRCH values: the first is consumed by
        // the `msg_send` itself (its return is not asserted), the
        // second by the empty-inbox `msg_try_recv` below. The
        // inbox delivery in between ignores the scripted queue.
        m.push_returns(&[-3, -3]);
        m.push_ipc(b"hello ipc");
        let msg = b"hi shell";
        m.syscall(
            SYS_MSG_SEND,
            3,
            msg.as_ptr() as u64,
            msg.len() as u64,
        );
        assert_eq!(m.ipc_sent, vec![(3, b"hi shell".to_vec())]);
        // The queued message arrives whole, even though the next
        // scripted return is -ESRCH (it stays queued for the
        // empty-inbox call below).
        let mut buf = [0u8; 32];
        assert_eq!(
            m.syscall(SYS_MSG_RECV, buf.as_mut_ptr() as u64, buf.len() as u64, 0),
            9
        );
        assert_eq!(&buf[..9], b"hello ipc");
        // Inbox empty now: the scripted -ESRCH comes back, and
        // the buffer is untouched.
        buf[0] = 0;
        assert_eq!(
            m.syscall(SYS_MSG_TRY_RECV, buf.as_mut_ptr() as u64, buf.len() as u64, 0),
            -3
        );
        assert_eq!(buf[0], 0);
        // A too-small buffer is -EINVAL and the message stays
        // queued for a bigger buffer.
        m.push_ipc(b"hello ipc");
        let mut small = [0u8; 3];
        assert_eq!(
            m.syscall(SYS_MSG_RECV, small.as_mut_ptr() as u64, small.len() as u64, 0),
            -22
        );
        let mut buf = [0u8; 32];
        assert_eq!(
            m.syscall(SYS_MSG_RECV, buf.as_mut_ptr() as u64, buf.len() as u64, 0),
            9
        );
        assert_eq!(&buf[..9], b"hello ipc");
    }

    #[test]
    fn mock_read_delivers_queued_stdin_then_falls_back() {
        // Queued stdin delivers bytes into the caller's buffer and
        // reports the delivered count, without consuming a scripted
        // return; once the queue is empty the old behaviour (scripted
        // return, nothing written) is back.
        let mut m = MockBackend::new();
        m.push_returns(&[-11]); // -EAGAIN, for the empty-queue read
        m.push_input(b"hi");
        let mut buf = [0u8; 8];
        assert_eq!(
            m.syscall(SYS_READ, FD_STDIN, buf.as_mut_ptr() as u64, 1),
            1
        );
        assert_eq!(buf[0], b'h');
        assert_eq!(
            m.syscall(SYS_READ, FD_STDIN, buf.as_mut_ptr() as u64, 8),
            1
        );
        assert_eq!(buf[0], b'i');
        // Queue empty now: the scripted -EAGAIN comes back, and the
        // buffer is untouched.
        buf[0] = 0;
        assert_eq!(
            m.syscall(SYS_READ, FD_STDIN, buf.as_mut_ptr() as u64, 8),
            -11
        );
        assert_eq!(buf[0], 0);
    }
}
