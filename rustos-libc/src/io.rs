//! Typed wrappers over the raw syscall layer.
//!
//! [`Syscalls`] borrows a [`SyscallBackend`] and exposes one method
//! per syscall. Argument/return conventions match the kernel side
//! (`rustos-process/src/syscall.rs` `dispatch`) exactly:
//!
//! * `read(fd, buf, len)` — a0 = fd, a1 = buf pointer, a2 = len.
//! * `write(fd, buf, len)` — same shape; returns bytes written.
//! * `open(path, flags)` — a0 = pointer to a NUL-terminated path,
//!   a1 = flags; returns the new fd.
//! * `close(fd)` — a0 = fd; returns 0.
//! * `yield()` — no arguments; returns 0.
//! * `getpid()` — no arguments; returns the pid.
//! * `uptime()` — no arguments; returns milliseconds since boot
//!   (RustOS-private syscall 1000).
//! * `spawn(path, argv_ptr, argc)` — a0 = pointer to a NUL-terminated
//!   path, a1 = pointer to a NULL-terminated array of pointers to
//!   NUL-terminated argument strings, a2 = argc; returns the new pid.
//!   (The kernel dispatch currently ignores the pointers and just
//!   allocates a pid — the pointer layout here is the contract the
//!   real handler should read; see the README limits.)
//! * `exit(code)` — a0 = code; never returns.
//! * `wait(pid)` — a0 = pid; returns the child's exit code. The
//!   kernel blocks the caller until the child exits (its dispatch
//!   returns `Blocked`), so from userspace this just looks like a
//!   call that returns late.
//! * `msg_send(dst_pid, buf, len)` — a0 = destination pid,
//!   a1 = message pointer, a2 = length; returns bytes sent.
//!   Unknown/dead pid: [`Error::SRCH`]; full mailbox:
//!   [`Error::AGAIN`]; empty or over-long message:
//!   [`Error::INVAL`] (rejected here, without trapping).
//! * `msg_recv(buf, len)` — a0 = buffer pointer, a1 = length;
//!   blocks until a message arrives, then returns bytes copied.
//!   A buffer smaller than the queued message is [`Error::INVAL`]
//!   and the message stays queued.
//! * `msg_try_recv(buf, len)` — like `msg_recv`, but returns
//!   [`Error::AGAIN`] at once when the mailbox is empty instead
//!   of blocking.
//! * `input_poll()` — a0 = buffer pointer, a1 = length (at least
//!   one [`InputEvent`], 12 bytes); returns `Ok(Some(event))`
//!   when one queued input event was delivered, `Ok(None)` when
//!   the queue is empty (the kernel's `-EAGAIN`, mapped here so
//!   a poll loop reads naturally), or an [`Error`] for anything
//!   else. RustOS-private syscall 1005 (Desktop Phase 1): one
//!   queue for keyboards and mice — the event's `kind` tag says
//!   which device it came from. No input device is
//!   [`Error::NOSYS`].
//! * `fb_takeover()` — no arguments; registers this task as the
//!   compositor (RustOS-private syscall 1006, Desktop Phase 2).
//!   Only one compositor at a time: a second caller is
//!   [`Error::BUSY`]; re-takeover by the registered compositor
//!   succeeds. After takeover the kernel stops mirroring console
//!   prints to the display.
//! * `fb_blit(pixels, x, y, w, h)` — a0 = pixel buffer pointer,
//!   a1 = buffer length in bytes, a2 = the rect packed by
//!   [`pack_blit_rect`]; copies a Bgr rect (4 bytes/pixel,
//!   row-major, caller stride == `w`) into the kernel
//!   framebuffer at (`x`, `y`) and flushes it. Compositor-only
//!   ([`Error::PERM`]), RustOS-private syscall 1007 (Desktop
//!   Phase 2). A short buffer or an out-of-screen or oversize
//!   rect is [`Error::INVAL`].
//! * `surface_submit(id, x, y, w, h, z, pixels)` — a0 = id (0
//!   allocates), a1 = the geometry packed by
//!   [`pack_surface_geom`], a2 = pixel buffer pointer (exactly
//!   `w*h*4` Bgr bytes — the length is implicit in the
//!   geometry); returns the surface id. RustOS-private syscall
//!   1008 (Desktop Phase 2). Oversize geometry is
//!   [`Error::FBIG`], a full pool is [`Error::NOSPC`], another
//!   task's id is [`Error::PERM`], an unknown id is
//!   [`Error::SRCH`].
//! * `surface_destroy(id)` — a0 = id; destroys your own surface.
//!   RustOS-private syscall 1009 (Desktop Phase 2).
//! * `surface_read(id, buf)` — a0 = id, a1 = buffer pointer,
//!   a2 = buffer length; compositor-only read of one surface's
//!   syscall 1010 (Desktop Phase 2). A zero-length buffer probes:
//!   returns the total bytes the surface needs without copying.
//!   A short buffer is [`Error::INVAL`], an unknown id is
//!   [`Error::SRCH`].
//!
//! Negative returns are translated into [`Error`]; callers never see
//! a raw negative number.

use crate::syscall::{
    check, pack_blit_rect, pack_surface_geom, Error, InputEvent, Result, SyscallBackend,
    TaskInfo, FD_STDOUT, INPUT_EVENT_LEN, MAX_SURFACE_H, MAX_SURFACE_W, SYS_CLOSE, SYS_EXIT, SYS_FB_BLIT,
    SYS_FB_TAKEOVER, SYS_FOCUS_SET, SYS_GETPID, SYS_INPUT_POLL, SYS_MSG_RECV, SYS_MSG_SEND, SYS_MSG_TRY_RECV,
    SYS_OPEN, SYS_PING, SYS_READ, SYS_SPAWN, SYS_SURFACE_DESTROY, SYS_SURFACE_READ,
    SYS_SURFACE_SUBMIT, SYS_TASK_LIST, SYS_UPTIME, SYS_WAIT, SYS_WRITE, SYS_YIELD,
};

/// `open` flags, re-exported from `rustos-syscall` (the single
/// source of truth, Batch 14 — they lived here before, and a
/// second definition is how a drift silently breaks `open`).
/// `O_CREAT` / `O_TRUNC` / `O_APPEND` moved here from local
/// definitions in Batch 15, for the same reason.
pub use crate::syscall::{
    O_APPEND, O_CREAT, O_DIRECTORY, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY,
};

/// Longest path (without the NUL) `open`/`spawn` will accept.
/// Longer paths are rejected with [`Error::NAMETOOLONG`].
pub const MAX_PATH_LEN: usize = 255;
/// Most arguments `spawn` will accept (not counting the NULL).
pub const MAX_ARGC: usize = 32;
/// Most bytes of argument text (including NULs) `spawn` packs.
pub const MAX_ARGV_BYTES: usize = 1024;

/// Typed syscall wrappers over a [`SyscallBackend`].
pub struct Syscalls<'a> {
    backend: &'a mut dyn SyscallBackend,
}

impl<'a> Syscalls<'a> {
    /// Wrap a backend. Real programs pass [`crate::default_backend()`]
    /// ([`crate::RealBackend`], the `syscall` instruction, since
    /// Batch 11 wired the kernel's MSR entry); tests pass
    /// [`crate::MockBackend`]. [`crate::Int80Backend`] (the
    /// `int 0x80` trap) is the fallback, selected by the
    /// `int80-backend` feature.
    pub fn new(backend: &'a mut dyn SyscallBackend) -> Self {
        Self { backend }
    }

    /// Reborrow the backend (e.g. to hand it to a [`crate::FileWriter`]).
    pub fn backend(&mut self) -> &mut dyn SyscallBackend {
        &mut *self.backend
    }

    /// One raw syscall; returns the raw `rax` value.
    pub fn raw(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
        self.backend.syscall(number, a0, a1, a2)
    }

    /// `read(fd, buf)`: read up to `buf.len()` bytes. Returns the
    /// number of bytes read; 0 means EOF.
    pub fn read(&mut self, fd: u64, buf: &mut [u8]) -> Result<usize> {
        let ret = self.raw(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64);
        Ok(check(ret)? as usize)
    }

    /// `write(fd, buf)`: write bytes. Returns the number written,
    /// which may be less than `buf.len()` — use
    /// [`crate::File::write_all`] when the whole buffer must go out.
    pub fn write(&mut self, fd: u64, buf: &[u8]) -> Result<usize> {
        let ret = self.raw(SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64);
        Ok(check(ret)? as usize)
    }

    /// `write` a whole string to a file descriptor.
    pub fn write_str(&mut self, fd: u64, s: &str) -> Result<usize> {
        self.write(fd, s.as_bytes())
    }

    /// Print a string to stdout (fd 1).
    pub fn print(&mut self, s: &str) -> Result<usize> {
        self.write_str(FD_STDOUT, s)
    }

    /// `open(path, flags)`: open a file, returning its fd.
    /// The path is copied into a stack buffer and NUL-terminated
    /// before the trap; paths longer than [`MAX_PATH_LEN`] bytes are
    /// rejected with [`Error::NAMETOOLONG`] without trapping.
    pub fn open(&mut self, path: &str, flags: u32) -> Result<u64> {
        let cpath = nul_terminate(path)?;
        let ret = self.raw(SYS_OPEN, cpath.as_ptr() as u64, flags as u64, 0);
        Ok(check(ret)? as u64)
    }

    /// `close(fd)`: close a file descriptor.
    pub fn close(&mut self, fd: u64) -> Result<()> {
        check(self.raw(SYS_CLOSE, fd, 0, 0))?;
        Ok(())
    }

    /// `yield()`: voluntarily give up the CPU.
    pub fn yield_now(&mut self) -> Result<()> {
        check(self.raw(SYS_YIELD, 0, 0, 0))?;
        Ok(())
    }

    /// `getpid()`: pid of the calling process.
    pub fn getpid(&mut self) -> Result<u32> {
        Ok(check(self.raw(SYS_GETPID, 0, 0, 0))? as u32)
    }

    /// `uptime()`: milliseconds since boot (PIT ticks * 10 at
    /// 100 Hz). RustOS-private syscall 1000 (see
    /// `crate::syscall::SYS_UPTIME`); added in Batch 9 for the
    /// userspace shell's `uptime` builtin.
    pub fn uptime(&mut self) -> Result<u64> {
        Ok(check(self.raw(SYS_UPTIME, 0, 0, 0))? as u64)
    }

    /// `spawn(path, argv)`: start a new process running `path` with
    /// arguments `argv` (argv[0] is conventionally the program name).
    /// Returns the child's pid. Paths longer than [`MAX_PATH_LEN`],
    /// more than [`MAX_ARGC`] arguments, or more than
    /// [`MAX_ARGV_BYTES`] bytes of argument text are rejected with
    /// [`Error::INVAL`] without trapping.
    pub fn spawn(&mut self, path: &str, argv: &[&str]) -> Result<u32> {
        if argv.len() > MAX_ARGC {
            return Err(Error::INVAL);
        }
        let cpath = nul_terminate(path)?;
        // Pack every argument NUL-terminated into one stack buffer
        // and build the NULL-terminated pointer array beside it.
        let mut arg_bytes = [0u8; MAX_ARGV_BYTES];
        let mut arg_ptrs = [0u64; MAX_ARGC + 1];
        let mut off = 0usize;
        for (i, arg) in argv.iter().enumerate() {
            let bytes = arg.as_bytes();
            if off + bytes.len() + 1 > MAX_ARGV_BYTES {
                return Err(Error::INVAL);
            }
            arg_bytes[off..off + bytes.len()].copy_from_slice(bytes);
            arg_bytes[off + bytes.len()] = 0;
            arg_ptrs[i] = arg_bytes.as_ptr() as u64 + off as u64;
            off += bytes.len() + 1;
        }
        arg_ptrs[argv.len()] = 0;
        let ret = self.raw(
            SYS_SPAWN,
            cpath.as_ptr() as u64,
            arg_ptrs.as_ptr() as u64,
            argv.len() as u64,
        );
        Ok(check(ret)? as u32)
    }

    /// `wait(pid)`: block until child `pid` exits, then return its
    /// exit code. Unknown pid: [`Error::BADF`] (matches the kernel
    /// dispatch, which has no other error for this case).
    pub fn wait(&mut self, pid: u32) -> Result<i32> {
        Ok(check(self.raw(SYS_WAIT, pid as u64, 0, 0))? as i32)
    }

    /// `msg_send(dst_pid, msg)`: send a message to another task's
    /// mailbox. Returns the bytes sent. Empty messages and
    /// messages over [`rustos_ipc::MAX_MSG_LEN`] bytes are
    /// rejected with [`Error::INVAL`] without trapping (the kernel
    /// would reject them the same way); an unknown or dead pid is
    /// [`Error::SRCH`], a full mailbox is [`Error::AGAIN`].
    pub fn msg_send(&mut self, dst_pid: u32, msg: &[u8]) -> Result<usize> {
        if msg.is_empty() || msg.len() > rustos_ipc::MAX_MSG_LEN {
            return Err(Error::INVAL);
        }
        let ret = self.raw(
            SYS_MSG_SEND,
            dst_pid as u64,
            msg.as_ptr() as u64,
            msg.len() as u64,
        );
        Ok(check(ret)? as usize)
    }

    /// `msg_recv(buf)`: block until a message arrives in this
    /// task's mailbox, then copy it into `buf` and return the
    /// byte count. A buffer smaller than the queued message is
    /// [`Error::INVAL`] and the message stays queued.
    pub fn msg_recv(&mut self, buf: &mut [u8]) -> Result<usize> {
        let ret = self.raw(SYS_MSG_RECV, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
        Ok(check(ret)? as usize)
    }

    /// `msg_try_recv(buf)`: like `msg_recv`, but returns
    /// [`Error::AGAIN`] at once when the mailbox is empty instead
    /// of blocking.
    pub fn msg_try_recv(&mut self, buf: &mut [u8]) -> Result<usize> {
        let ret = self.raw(SYS_MSG_TRY_RECV, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
        Ok(check(ret)? as usize)
    }

    /// `ping(target)`: send one ICMP echo request to `target`
    /// (four octets) and return the round-trip time in
    /// milliseconds. RustOS-private syscall 1004 (Phase 7 of
    /// the RISC-V port); the kernel owns the whole exchange
    /// (ARP + ICMP) — userspace just asks for the RTT. No
    /// network device is [`Error::NOSYS`], an unanswered ARP
    /// request is [`Error::HOSTUNREACH`], an unanswered echo
    /// request is [`Error::TIMEDOUT`].
    pub fn ping(&mut self, target: [u8; 4]) -> Result<u64> {
        let packed = u32::from_be_bytes(target) as u64;
        Ok(check(self.raw(SYS_PING, packed, 0, 0))? as u64)
    }

    /// `input_poll()`: non-blocking poll for one queued input
    /// event. Returns `Ok(Some(event))` when the kernel
    /// delivered one (the event's `kind` tag says whether it
    /// came from a keyboard or a mouse), `Ok(None)` when the
    /// queue is empty — the kernel's `-EAGAIN`, mapped here so
    /// a poll loop reads as "nothing yet, yield and retry" —
    /// and any other error as-is (no input device is
    /// [`Error::NOSYS`]). RustOS-private syscall 1005
    /// (Desktop Phase 1). The kernel writes exactly one
    /// [`InputEvent`] (12 bytes) into the stack buffer; on
    /// x86 the kernel answers `-ENOSYS` (no virtio-input
    /// there), so this degrades cleanly instead of trapping.
    pub fn input_poll(&mut self) -> Result<Option<InputEvent>> {
        let mut buf = [0u8; INPUT_EVENT_LEN];
        let ret = self.raw(
            SYS_INPUT_POLL,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            0,
        );
        match check(ret) {
            Ok(1) => Ok(Some(InputEvent::from_bytes(&buf))),
            Ok(_) => Ok(None),
            Err(Error::AGAIN) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `fb_takeover()`: register this task as the compositor.
    /// Returns `Ok(())` on success (including an idempotent
    /// re-takeover by the registered compositor). A second
    /// compositor is [`Error::BUSY`]; no GPU is
    /// [`Error::NOSYS`]. RustOS-private syscall 1006 (Desktop
    /// Phase 2).
    pub fn fb_takeover(&mut self) -> Result<()> {
        check(self.raw(SYS_FB_TAKEOVER, 0, 0, 0))?;
        Ok(())
    }

    /// `fb_blit(pixels, x, y, w, h)`: copy a Bgr rect (4
    /// bytes/pixel, row-major, caller stride == `w`) from
    /// `pixels` into the kernel framebuffer at (`x`, `y`) and
    /// flush that rect. Only the registered compositor may call
    /// it ([`Error::PERM`]). The buffer must hold at least
    /// `w*h*4` bytes — shorter is [`Error::INVAL`] without
    /// trapping (the kernel would reject it the same way); a
    /// zero-sized rect is [`Error::INVAL`] too. RustOS-private
    /// syscall 1007 (Desktop Phase 2).
    pub fn fb_blit(&mut self, pixels: &[u8], x: u32, y: u32, w: u32, h: u32) -> Result<()> {
        if w == 0 || h == 0 {
            return Err(Error::INVAL);
        }
        let need = (w as usize) * (h as usize) * 4;
        if pixels.len() < need {
            return Err(Error::INVAL);
        }
        check(self.raw(
            SYS_FB_BLIT,
            pixels.as_ptr() as u64,
            pixels.len() as u64,
            pack_blit_rect(x, y, w, h),
        ))?;
        Ok(())
    }

    /// `surface_submit(id, x, y, w, h, z, pixels)`: submit
    /// pixels into the kernel surface relay pool. `id == 0`
    /// allocates a new surface and returns its id; `id != 0`
    /// updates the caller's OWN surface. `pixels` must hold
    /// exactly `w*h*4` Bgr bytes — shorter is [`Error::INVAL`]
    /// without trapping, and oversize geometry (`w` over
    /// [`MAX_SURFACE_W`] or `h` over [`MAX_SURFACE_H`]) is
    /// [`Error::FBIG`] without trapping (the kernel would reject
    /// both the same way). A zero-sized surface is
    /// [`Error::INVAL`]. RustOS-private syscall 1008 (Desktop
    /// Phase 2).
    pub fn surface_submit(
        &mut self,
        id: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        z: u32,
        pixels: &[u8],
    ) -> Result<u32> {
        if w == 0 || h == 0 {
            return Err(Error::INVAL);
        }
        if w > MAX_SURFACE_W || h > MAX_SURFACE_H {
            return Err(Error::FBIG);
        }
        let need = (w as usize) * (h as usize) * 4;
        if pixels.len() < need {
            return Err(Error::INVAL);
        }
        let ret = check(self.raw(
            SYS_SURFACE_SUBMIT,
            id as u64,
            pack_surface_geom(x, y, w, h, z),
            pixels.as_ptr() as u64,
        ))?;
        Ok(ret as u32)
    }

    /// `surface_destroy(id)`: destroy the caller's own surface.
    /// Unknown id is [`Error::SRCH`], another task's surface is
    /// [`Error::PERM`]. RustOS-private syscall 1009 (Desktop
    /// Phase 2).
    pub fn surface_destroy(&mut self, id: u32) -> Result<()> {
        check(self.raw(SYS_SURFACE_DESTROY, id as u64, 0, 0))?;
        Ok(())
    }

    /// `surface_read(id, buf)`: compositor-only read of one
    /// surface's header plus pixels into `buf`, returning the
    /// bytes copied. A zero-length `buf` probes: it returns the
    /// total bytes the surface needs (header + pixels) without
    /// copying — the caller then reads with a big enough buffer.
    /// A short buffer is [`Error::INVAL`] (the surface stays
    /// queued for a bigger buffer, like a too-small `msg_recv`),
    /// an unknown id is [`Error::SRCH`], a non-compositor is
    /// [`Error::PERM`]. RustOS-private syscall 1010 (Desktop
    /// Phase 2). The header is
    /// [`crate::syscall::SurfaceHeader::from_bytes`] over the
    /// first [`crate::syscall::SURFACE_HEADER_LEN`] bytes of `buf`.
    pub fn surface_read(&mut self, id: u32, buf: &mut [u8]) -> Result<usize> {
        let ret = self.raw(
            SYS_SURFACE_READ,
            id as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        );
        Ok(check(ret)? as usize)
    }

    /// `focus_set(pid)`: set the keyboard-focus pid. After this,
    /// keyboard events from `input_poll` go ONLY to `pid` — any
    /// other caller gets `Ok(None)` without consuming the event
    /// (the kernel's `-EAGAIN`, mapped here). `pid == 0` clears
    /// the focus (back to the legacy Phase 1 behaviour: any
    /// poller gets keyboard events). An unknown (or dead) pid is
    /// [`Error::SRCH`]; no input routing is [`Error::NOSYS`].
    /// Mouse events are not affected by focus (they go to the
    /// framebuffer-takeover pid once one exists). RustOS-private
    /// syscall 1011 (Desktop Phase 3). The terminal calls this
    /// once at startup with its own pid; the compositor calls it
    /// on a click, with the clicked surface's owner pid.
    pub fn focus_set(&mut self, pid: u64) -> Result<()> {
        check(self.raw(SYS_FOCUS_SET, pid, 0, 0))?;
        Ok(())
    }

    /// `task_list(buf)`: fill `buf` with [`TaskInfo`] entries —
    /// one per live userspace task, in pid order — and return how
    /// many were written. A buffer holding no whole entry returns
    /// `Ok(0)`, never an error; a buffer shorter than the live
    /// task count returns as many entries as fit (the caller
    /// re-polls with a bigger buffer when the count equals the
    /// capacity). Kernel tasks (idle, workers) are not listed.
    /// RustOS-private syscall 1012 (Desktop Phase 3): the
    /// compositor's panel list.
    pub fn task_list(&mut self, buf: &mut [TaskInfo]) -> Result<usize> {
        let ret = self.raw(
            SYS_TASK_LIST,
            buf.as_mut_ptr() as u64,
            (buf.len() * core::mem::size_of::<TaskInfo>()) as u64,
            0,
        );
        Ok(check(ret)? as usize)
    }

    /// `exit(code)`: the raw trap. Returns whatever the kernel
    /// returns — which should be "never", but a mock backend returns
    /// normally, so tests use this to assert on the trap itself.
    pub fn exit_raw(&mut self, code: i32) -> i64 {
        self.raw(SYS_EXIT, code as u64, 0, 0)
    }

    /// `exit(code)`: terminate this process. Never returns; if the
    /// trap ever does return (it must not), spin forever rather than
    /// running on into freed userspace state.
    pub fn exit(&mut self, code: i32) -> ! {
        let _ = self.exit_raw(code);
        loop {
            core::hint::spin_loop();
        }
    }
}

/// Copy `s` into a NUL-terminated stack buffer for a syscall that
/// takes a C string. Errors with [`Error::NAMETOOLONG`] if too long.
fn nul_terminate(s: &str) -> Result<[u8; MAX_PATH_LEN + 1]> {
    let bytes = s.as_bytes();
    if bytes.len() > MAX_PATH_LEN {
        return Err(Error::NAMETOOLONG);
    }
    let mut buf = [0u8; MAX_PATH_LEN + 1];
    buf[..bytes.len()].copy_from_slice(bytes);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syscall::{
        surface_read_size, MockBackend, SurfaceHeader, TaskInfo, SURFACE_HEADER_LEN, SYS_CLOSE, SYS_EXIT,
        SYS_FOCUS_SET, SYS_GETPID, SYS_INPUT_POLL, SYS_MSG_RECV, SYS_MSG_SEND, SYS_MSG_TRY_RECV, SYS_OPEN,
        SYS_READ, SYS_SPAWN, SYS_TASK_LIST, SYS_UPTIME, SYS_WAIT, SYS_WRITE, SYS_YIELD,
    };

    /// Run `f` against a fresh `Syscalls` over a mock with the given
    /// scripted returns, then hand the mock back for assertions.
    /// (`Syscalls` borrows the mock, so it must be dropped before the
    /// mock is inspected — the closure scope does that.)
    fn with_mock<R>(returns: &[i64], f: impl FnOnce(&mut Syscalls) -> R) -> (MockBackend, R) {
        let mut mock = MockBackend::new();
        mock.push_returns(returns);
        let r = {
            let mut sys = Syscalls::new(&mut mock);
            f(&mut sys)
        };
        (mock, r)
    }

    #[test]
    fn write_sends_right_number_and_args() {
        let msg = b"hello";
        let (mock, r) = with_mock(&[5], |sys| sys.write(FD_STDOUT, msg));
        assert_eq!(r, Ok(5));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_WRITE);
        assert_eq!(call.a0, FD_STDOUT);
        assert_eq!(call.a1, msg.as_ptr() as u64);
        assert_eq!(call.a2, 5);
        assert_eq!(mock.output, b"hello");
    }

    #[test]
    fn read_sends_right_args_and_maps_return() {
        let mut buf = [0u8; 8];
        let buf_ptr = buf.as_mut_ptr() as u64;
        let (mock, r) = with_mock(&[3], |sys| sys.read(0, &mut buf));
        assert_eq!(r, Ok(3));
        let call = mock.last_call().unwrap();
        assert_eq!((call.number, call.a0, call.a1, call.a2), (SYS_READ, 0, buf_ptr, 8));
    }

    #[test]
    fn error_returns_become_typed_errors() {
        let (mock, r) = with_mock(&[-9, -22, -38, -11], |sys| {
            (
                sys.write(9, b"x"),
                sys.close(1),
                sys.getpid(),
                sys.yield_now(),
            )
        });
        assert_eq!(
            r,
            (
                Err(Error::BADF),
                Err(Error::INVAL),
                Err(Error::NOSYS),
                Err(Error::AGAIN),
            )
        );
        assert_eq!(mock.calls.len(), 4);
    }

    #[test]
    fn open_close_yield_getpid() {
        let (mock, r) = with_mock(&[3, 0, 0, 42], |sys| {
            let opened = sys.open("/etc/passwd", O_RDONLY);
            let closed = sys.close(3);
            let yielded = sys.yield_now();
            let pid = sys.getpid();
            (opened, closed, yielded, pid)
        });
        assert_eq!(r, (Ok(3), Ok(()), Ok(()), Ok(42)));
        assert_eq!(mock.open_paths, vec![b"/etc/passwd".to_vec()]);
        let numbers: Vec<u64> = mock.calls.iter().map(|c| c.number).collect();
        assert_eq!(numbers, vec![SYS_OPEN, SYS_CLOSE, SYS_YIELD, SYS_GETPID]);
        assert_eq!(mock.calls[0].a1, O_RDONLY as u64);
        assert_eq!(mock.calls[1].a0, 3);
    }

    #[test]
    fn uptime_returns_milliseconds_from_syscall_1000() {
        let (mock, r) = with_mock(&[12340], |sys| sys.uptime());
        assert_eq!(r, Ok(12340));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_UPTIME);
        assert_eq!((call.a0, call.a1, call.a2), (0, 0, 0));
    }

    #[test]
    fn open_rejects_overlong_path_without_trapping() {
        let long = "a".repeat(MAX_PATH_LEN + 1);
        let (mock, r) = with_mock(&[], |sys| sys.open(&long, O_RDONLY));
        assert_eq!(r, Err(Error::NAMETOOLONG));
        assert!(mock.calls.is_empty());
    }

    #[test]
    fn spawn_sends_path_argv_and_argc() {
        let (mock, r) = with_mock(&[100], |sys| {
            sys.spawn("/bin/hello", &["hello", "a", "b"])
        });
        assert_eq!(r, Ok(100));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_SPAWN);
        assert_eq!(call.a2, 3);
        assert_eq!(mock.spawns.len(), 1);
        assert_eq!(mock.spawns[0].0, b"/bin/hello");
        assert_eq!(
            mock.spawns[0].1,
            vec![b"hello".to_vec(), b"a".to_vec(), b"b".to_vec()]
        );
    }

    #[test]
    fn spawn_rejects_too_many_args_without_trapping() {
        let args: [&str; 33] = ["x"; 33];
        let (mock, r) = with_mock(&[], |sys| sys.spawn("/bin/x", &args));
        assert_eq!(r, Err(Error::INVAL));
        assert!(mock.calls.is_empty());
    }

    #[test]
    fn msg_send_recv_try_recv() {
        // `msg_send` traps (dst pid, pointer, length) and returns
        // the bytes sent; `msg_recv` / `msg_try_recv` trap
        // (pointer, length) and return the bytes copied. The mock
        // delivers a queued message for the receives.
        let mut mock = MockBackend::new();
        mock.default_return = 4096;
        mock.push_ipc(b"hello ipc");
        // Script the send's return (the mock answers scripted /
        // default values, not byte counts — the byte count is the
        // kernel's answer on the real path).
        mock.push_returns(&[8]);
        let msg = b"hi shell";
        let (sent, recvd, got) = {
            let mut sys = Syscalls::new(&mut mock);
            let sent = sys.msg_send(3, msg);
            let mut buf = [0u8; 32];
            let recvd = sys.msg_recv(&mut buf);
            let got = match recvd {
                Ok(n) => buf[..n].to_vec(),
                Err(_) => Vec::new(),
            };
            // Inbox empty now: the mock answers its default_return
            // for try_recv — the point here is only the trap's
            // shape (the real kernel would answer -EAGAIN; that
            // error path is covered by msg_try_recv_empty_is_eagain).
            let mut buf2 = [0u8; 32];
            let _ = sys.msg_try_recv(&mut buf2);
            (sent, recvd, got)
        };
        assert_eq!(sent, Ok(8));
        assert_eq!(recvd, Ok(9));
        assert_eq!(got, b"hello ipc");
        let sends = mock.calls_for(SYS_MSG_SEND);
        assert_eq!(sends.len(), 1);
        assert_eq!(
            (sends[0].a0, sends[0].a1, sends[0].a2),
            (3, msg.as_ptr() as u64, 8)
        );
        assert_eq!(mock.ipc_sent, vec![(3, b"hi shell".to_vec())]);
        let recvs = mock.calls_for(SYS_MSG_RECV);
        assert_eq!(recvs.len(), 1);
        assert_eq!(recvs[0].a1, 32);
        let tries = mock.calls_for(SYS_MSG_TRY_RECV);
        assert_eq!(tries.len(), 1);
        assert_eq!(tries[0].a1, 32);
    }

    #[test]
    fn msg_send_rejects_empty_and_overlong_without_trapping() {
        // The wrapper validates locally (like `open`'s path
        // length and `spawn`'s argc): no trap for a message the
        // kernel would reject anyway.
        let long = [b'x'; rustos_ipc::MAX_MSG_LEN + 1];
        // Script the valid send's return: the first two calls
        // never trap, so the one queued value goes to the third.
        let (mock, r) = with_mock(&[8], |sys| {
            (
                sys.msg_send(3, b""),
                sys.msg_send(3, &long),
                sys.msg_send(3, b"ok"),
            )
        });
        assert_eq!(r, (Err(Error::INVAL), Err(Error::INVAL), Ok(8)));
        // Only the valid send trapped.
        assert_eq!(mock.calls_for(SYS_MSG_SEND).len(), 1);
        assert_eq!(mock.ipc_sent.len(), 1);
    }

    #[test]
    fn msg_try_recv_empty_is_eagain() {
        // No queued message and a scripted -EAGAIN: the error
        // surfaces as typed `Error::AGAIN`.
        let (mock, r) = with_mock(&[-11], |sys| {
            let mut buf = [0u8; 32];
            sys.msg_try_recv(&mut buf)
        });
        assert_eq!(r, Err(Error::AGAIN));
        assert_eq!(mock.calls_for(SYS_MSG_TRY_RECV).len(), 1);
    }

    #[test]
    fn ping_packs_the_target_big_endian_and_returns_the_rtt() {
        // A scripted 3 ms reply: the target goes out as one
        // big-endian u32 in a0, and the RTT comes back as u64.
        let (mock, r) = with_mock(&[3], |sys| sys.ping([10, 0, 2, 2]));
        assert_eq!(r, Ok(3));
        let calls = mock.calls_for(SYS_PING);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].a0, 0x0a000202);
        assert_eq!(calls[0].a1, 0);
        assert_eq!(calls[0].a2, 0);
    }

    #[test]
    fn ping_errors_surface_as_typed_errors() {
        // -ENOSYS (no network) and -ETIMEDOUT (no echo reply).
        let (mock, r) = with_mock(&[-38, -110], |sys| (sys.ping([10, 0, 2, 2]), sys.ping([10, 0, 2, 2])));
        assert_eq!(r, (Err(Error::NOSYS), Err(Error::TIMEDOUT)));
        assert_eq!(mock.calls_for(SYS_PING).len(), 2);
    }

    #[test]
    fn input_poll_delivers_one_event() {
        // A scripted 1 (one event delivered): the trap goes out
        // as SYS_INPUT_POLL with a 12-byte buffer, and the
        // result is Some(event). The mock backend never writes
        // the buffer, so the event decodes as the zero event —
        // the byte decoding itself is pinned in rustos-syscall's
        // `input_event_bytes_round_trip`, not here.
        let (mock, r) = with_mock(&[1], |sys| sys.input_poll());
        assert_eq!(r, Ok(Some(InputEvent::default())));
        let calls = mock.calls_for(SYS_INPUT_POLL);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].a1, INPUT_EVENT_LEN as u64);
        assert_eq!(calls[0].a2, 0);
    }

    #[test]
    fn input_poll_empty_is_none_not_an_error() {
        // -EAGAIN (empty queue) maps to Ok(None) — a poll loop
        // reads it as "nothing yet", not as a failure.
        let (mock, r) = with_mock(&[-11], |sys| sys.input_poll());
        assert_eq!(r, Ok(None));
        assert_eq!(mock.calls_for(SYS_INPUT_POLL).len(), 1);
    }

    #[test]
    fn input_poll_no_device_is_enosys() {
        // -ENOSYS (no input device — the x86 answer) surfaces
        // as the typed error, not as None.
        let (_mock, r) = with_mock(&[-38], |sys| sys.input_poll());
        assert_eq!(r, Err(Error::NOSYS));
    }

    #[test]
    fn wait_and_exit_raw() {
        let (mock, r) = with_mock(&[7, 0], |sys| (sys.wait(100), sys.exit_raw(3)));
        assert_eq!(r, (Ok(7), 0));
        assert_eq!(mock.calls.len(), 2);
        assert_eq!((mock.calls[0].number, mock.calls[0].a0), (SYS_WAIT, 100));
        assert_eq!((mock.calls[1].number, mock.calls[1].a0), (SYS_EXIT, 3));
    }

    #[test]
    fn wait_error_on_unknown_pid() {
        let (_mock, r) = with_mock(&[-9], |sys| sys.wait(999));
        assert_eq!(r, Err(Error::BADF));
    }

    #[test]
    fn fb_takeover_traps_with_no_args() {
        let (mock, r) = with_mock(&[0], |sys| sys.fb_takeover());
        assert_eq!(r, Ok(()));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_FB_TAKEOVER);
        assert_eq!((call.a0, call.a1, call.a2), (0, 0, 0));
    }

    #[test]
    fn fb_takeover_busy_surfaces_as_typed_error() {
        // -EBUSY (a second compositor): the typed error, not a
        // success.
        let (_mock, r) = with_mock(&[-16], |sys| sys.fb_takeover());
        assert_eq!(r, Err(Error::BUSY));
    }

    #[test]
    fn fb_blit_packs_the_rect_and_traps() {
        // A 200x150 rect at (100, 100): the trap carries the
        // pixel pointer, the byte length, and the packed rect.
        let pixels = [0x11u8; 200 * 150 * 4];
        let (mock, r) = with_mock(&[0], |sys| sys.fb_blit(&pixels, 100, 100, 200, 150));
        assert_eq!(r, Ok(()));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_FB_BLIT);
        assert_eq!(call.a0, pixels.as_ptr() as u64);
        assert_eq!(call.a1, (200 * 150 * 4) as u64);
        assert_eq!(call.a2, pack_blit_rect(100, 100, 200, 150));
    }

    #[test]
    fn fb_blit_rejects_short_buffer_and_zero_rect_without_trapping() {
        // A buffer shorter than w*h*4, and a zero-sized rect, are
        // local -EINVAL — no trap for a rect the kernel would
        // reject anyway.
        let pixels = [0u8; 10];
        let (mock, r) = with_mock(&[], |sys| {
            (
                sys.fb_blit(&pixels, 0, 0, 200, 150),
                sys.fb_blit(&pixels, 0, 0, 0, 10),
                sys.fb_blit(&pixels, 0, 0, 10, 0),
            )
        });
        assert_eq!(r, (Err(Error::INVAL), Err(Error::INVAL), Err(Error::INVAL)));
        assert!(mock.calls_for(SYS_FB_BLIT).is_empty());
    }

    #[test]
    fn fb_blit_perm_surfaces_as_typed_error() {
        // -EPERM (a non-compositor blitting): the typed error.
        let pixels = [0u8; 4];
        let (_mock, r) = with_mock(&[-1], |sys| sys.fb_blit(&pixels, 0, 0, 1, 1));
        assert_eq!(r, Err(Error::PERM));
    }

    #[test]
    fn surface_submit_allocates_and_packs_geometry() {
        // id 0 allocates: the trap carries id 0, the packed
        // geometry, and the pixel pointer; the return is the new
        // surface id.
        let pixels = [0x22u8; 200 * 150 * 4];
        let (mock, r) = with_mock(&[3], |sys| {
            sys.surface_submit(0, 100, 100, 200, 150, 7, &pixels)
        });
        assert_eq!(r, Ok(3));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_SURFACE_SUBMIT);
        assert_eq!(call.a0, 0);
        assert_eq!(call.a1, pack_surface_geom(100, 100, 200, 150, 7));
        assert_eq!(call.a2, pixels.as_ptr() as u64);
    }

    #[test]
    fn surface_submit_update_uses_the_given_id() {
        // id != 0 updates: the id travels in a0, and the return
        // is the same id back.
        let pixels = [0u8; 4];
        let (mock, r) = with_mock(&[3], |sys| sys.surface_submit(3, 0, 0, 1, 1, 0, &pixels));
        assert_eq!(r, Ok(3));
        assert_eq!(mock.last_call().unwrap().a0, 3);
    }

    #[test]
    fn surface_submit_rejects_oversize_and_short_without_trapping() {
        // Oversize geometry is local -EFBIG, a short pixel buffer
        // is local -EINVAL, a zero-sized surface is local -EINVAL
        // — no trap for a submit the kernel would reject anyway.
        let pixels = [0u8; 10];
        let big = [0u8; 4];
        let (mock, r) = with_mock(&[], |sys| {
            (
                sys.surface_submit(0, 0, 0, 257, 10, 0, &big),
                sys.surface_submit(0, 0, 0, 10, 257, 0, &big),
                sys.surface_submit(0, 0, 0, 200, 150, 0, &pixels),
                sys.surface_submit(0, 0, 0, 0, 10, 0, &big),
            )
        });
        assert_eq!(
            r,
            (
                Err(Error::FBIG),
                Err(Error::FBIG),
                Err(Error::INVAL),
                Err(Error::INVAL),
            )
        );
        assert!(mock.calls_for(SYS_SURFACE_SUBMIT).is_empty());
    }

    #[test]
    fn surface_destroy_traps_with_the_id() {
        let (mock, r) = with_mock(&[0], |sys| sys.surface_destroy(3));
        assert_eq!(r, Ok(()));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_SURFACE_DESTROY);
        assert_eq!(call.a0, 3);
        assert_eq!((call.a1, call.a2), (0, 0));
    }

    #[test]
    fn surface_read_traps_and_returns_the_byte_count() {
        // A 64-byte buffer: the trap carries the id, the buffer
        // pointer, and the length; the return is the bytes copied.
        let mut buf = [0u8; 64];
        let buf_ptr = buf.as_mut_ptr() as u64;
        let (mock, r) = with_mock(&[64], |sys| sys.surface_read(3, &mut buf));
        assert_eq!(r, Ok(64));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_SURFACE_READ);
        assert_eq!((call.a0, call.a1, call.a2), (3, buf_ptr, 64));
    }

    #[test]
    fn surface_read_zero_length_probes_for_the_size() {
        // The probe: an empty buffer traps with length 0, and the
        // return is the total bytes the surface needs (header +
        // pixels) — no copy, no error.
        let mut buf = [0u8; 0];
        let (mock, r) = with_mock(&[SURFACE_HEADER_LEN as i64 + 200 * 150 * 4], |sys| {
            sys.surface_read(3, &mut buf)
        });
        assert_eq!(r, Ok(SURFACE_HEADER_LEN + 200 * 150 * 4));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_SURFACE_READ);
        assert_eq!((call.a0, call.a2), (3, 0));
        // The header shape the probe size implies decodes — and
        // carries the submitting pid as its owner (Desktop Phase
        // 3, the click-to-focus target).
        let header = SurfaceHeader::new(3, 100, 100, 200, 150, 7, 5);
        assert_eq!(
            surface_read_size(header.w, header.h),
            SURFACE_HEADER_LEN + 200 * 150 * 4
        );
        assert_eq!(header.owner, 5);
        assert_eq!(SURFACE_HEADER_LEN, 32);
    }

    #[test]
    fn surface_read_errors_surface_as_typed_errors() {
        // -ESRCH (unknown id) and -EPERM (non-compositor).
        let mut buf = [0u8; 64];
        let (_mock, r) = with_mock(&[-3, -1], |sys| {
            (
                sys.surface_read(99, &mut buf),
                sys.surface_read(3, &mut buf),
            )
        });
        assert_eq!(r, (Err(Error::SRCH), Err(Error::PERM)));
    }

    #[test]
    fn focus_set_traps_with_the_pid() {
        // Desktop Phase 3: the trap carries the pid in a0 and
        // nothing else; 0 is the clear. -ESRCH surfaces as the
        // typed error.
        let (mock, r) = with_mock(&[0], |sys| sys.focus_set(5));
        assert_eq!(r, Ok(()));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_FOCUS_SET);
        assert_eq!(call.a0, 5);
        assert_eq!((call.a1, call.a2), (0, 0));
        let (_mock, r) = with_mock(&[-3], |sys| sys.focus_set(99));
        assert_eq!(r, Err(Error::SRCH));
        let (mock, r) = with_mock(&[0], |sys| sys.focus_set(0));
        assert_eq!(r, Ok(()));
        assert_eq!(mock.last_call().unwrap().a0, 0);
    }

    #[test]
    fn task_list_traps_with_pointer_and_byte_length() {
        // Desktop Phase 3: the trap carries the TaskInfo buffer's
        // pointer in a0 and its BYTE length in a1 (four entries
        // is 4 * 24 = 96 bytes); the return is the entry count.
        let mut buf = [TaskInfo::default(); 4];
        let buf_ptr = buf.as_mut_ptr() as u64;
        let (mock, r) = with_mock(&[3], |sys| sys.task_list(&mut buf));
        assert_eq!(r, Ok(3));
        let call = mock.last_call().unwrap();
        assert_eq!(call.number, SYS_TASK_LIST);
        assert_eq!((call.a0, call.a1, call.a2), (buf_ptr, 96, 0));
        // An empty buffer traps with length 0 and returns 0.
        let mut empty = [TaskInfo::default(); 0];
        let (_mock, r) = with_mock(&[0], |sys| sys.task_list(&mut empty));
        assert_eq!(r, Ok(0));
    }
}
