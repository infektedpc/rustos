//! The pty: spawn a shell (or any command) as a session leader
//! with the pty slave as its controlling terminal, and talk to
//! it over the master fd.
//!
//! Spawning uses `nix::pty::forkpty`: the child side is already
//! a session leader with the slave as its controlling terminal
//! when it returns, so the child only has to `execvp` — which
//! is also why Ctrl-C reaches the foreground process group as
//! SIGINT (the line discipline delivers it; the terminal never
//! synthesizes the signal itself). Resizing uses the TIOCSWINSZ
//! ioctl on the master plus SIGWINCH to the child's process
//! group (the child is a session leader, so its pgid is its
//! pid).
//!
//! Reading the master after the child exits returns EIO on
//! Linux; [`Pty::read`] maps that to `Ok(0)` (EOF), so the
//! event loop treats it as "the child is gone" without
//! special-casing errno.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::pty::{forkpty, ForkptyResult, Winsize};
use nix::sys::signal::{killpg, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;

nix::ioctl_write_ptr_bad!(tiocswinsz, nix::libc::TIOCSWINSZ, Winsize);

/// A spawned pty child: the master fd and the child's pid.
pub struct Pty {
    master: OwnedFd,
    child: Pid,
}

impl Pty {
    /// Spawn `program` with `args` in a new pty, sized
    /// `cols` x `rows` (at least 1x1). The child's stdin,
    /// stdout, and stderr are all the pty slave, which is its
    /// controlling terminal. A program that cannot be exec'd
    /// (missing binary, bad path) makes the child exit 127 —
    /// the spawn itself still succeeds, and the parent sees
    /// EOF on the master; a NUL byte in the program or an
    /// argument is a clean error here instead.
    pub fn spawn(program: &str, args: &[String], cols: u16, rows: u16) -> Result<Pty, String> {
        let prog = CString::new(program)
            .map_err(|_| format!("program {program:?} contains a NUL byte"))?;
        let mut argv: Vec<CString> = Vec::with_capacity(args.len() + 1);
        argv.push(prog.clone());
        for arg in args {
            argv.push(
                CString::new(arg.as_str())
                    .map_err(|_| format!("argument {arg:?} contains a NUL byte"))?,
            );
        }
        let winsize = Winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: forkpty is called on the main thread before
        // the event loop (and before any other thread exists),
        // so the child runs in a single-threaded process. In
        // the Child arm the only calls are execvp (async-signal
        // safe) and _exit — no allocation, no destructors.
        let result =
            unsafe { forkpty(Some(&winsize), None) }.map_err(|e| format!("forkpty: {e}"))?;
        match result {
            ForkptyResult::Parent { master, child } => {
                // Non-blocking master: the event loop polls it
                // and reads until WouldBlock, so a blocking
                // read here would stall the whole client.
                let flags =
                    rustix::fs::fcntl_getfl(&master).map_err(|e| format!("fcntl_getfl: {e}"))?;
                rustix::fs::fcntl_setfl(&master, flags | rustix::fs::OFlags::NONBLOCK)
                    .map_err(|e| format!("fcntl_setfl: {e}"))?;
                Ok(Pty { master, child })
            }
            ForkptyResult::Child => {
                // In the child: exec the program. On failure
                // there is nothing to report to (the pty is
                // the only channel, and the parent is about to
                // see EOF) — exit 127, the shell convention.
                let _ = nix::unistd::execvp(&prog, &argv);
                // SAFETY: _exit is async-signal-safe; this is
                // the child after fork, before any exec.
                unsafe { nix::libc::_exit(127) }
            }
        }
    }

    /// The child's pid (also its process-group id: it is a
    /// session leader).
    pub fn child_pid(&self) -> i32 {
        self.child.as_raw()
    }

    /// Resize the pty to `cols` x `rows` and send SIGWINCH to
    /// the child's process group, so the shell (and `stty`)
    /// see the new size. A SIGWINCH that cannot be delivered
    /// (the child already exited) is ignored — the ioctl is
    /// the part that matters.
    pub fn set_winsize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let winsize = Winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the ioctl writes a plain Winsize struct to
        // the kernel; the pointer is valid for the call.
        let ret = unsafe { tiocswinsz(self.master.as_raw_fd(), &winsize as *const Winsize) };
        ret.map_err(|e| format!("TIOCSWINSZ: {e}"))?;
        let _ = killpg(self.child, Signal::SIGWINCH);
        Ok(())
    }

    /// Read from the master. Returns `Ok(0)` when the child
    /// has exited (Linux reports EIO on the master then) —
    /// the caller treats 0 as EOF.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match rustix::io::read(&self.master, buf) {
            Ok(n) => Ok(n),
            Err(e) if e.raw_os_error() == nix::libc::EIO => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    /// Write all of `bytes` to the master (the child's stdin).
    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let mut off = 0;
        while off < bytes.len() {
            match rustix::io::write(&self.master, &bytes[off..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write to pty master",
                    ));
                }
                Ok(n) => off += n,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Reap the child if it has exited (non-blocking). Returns
    /// `Some(status)` once the child is reaped, `None` while it
    /// still runs. Call after EOF on the master so the child
    /// does not linger as a zombie.
    pub fn try_reap(&self) -> Option<WaitStatus> {
        match waitpid(self.child, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => None,
            Ok(status) => Some(status),
            Err(_) => None,
        }
    }
}

impl AsFd for Pty {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Read from the pty until `needle` appears or the timeout
    /// hits. Returns everything read so far.
    fn read_until(pty: &Pty, needle: &[u8], timeout: Duration) -> Vec<u8> {
        let mut out = Vec::new();
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 1024];
        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    if out.windows(needle.len()).any(|w| w == needle) {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
        out
    }

    #[test]
    fn echo_and_exit() {
        let pty = Pty::spawn("/bin/echo", &["hello".to_string()], 80, 24).unwrap();
        let out = read_until(&pty, b"hello", Duration::from_secs(5));
        assert!(
            out.windows(5).any(|w| w == b"hello"),
            "echo output missing: {out:?}"
        );
        // The child exited: EOF on the master, then reapable.
        // (EOF may take a moment after the last output — the
        // child exits right after printing — so poll for it.)
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 64];
        let mut eof = false;
        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("read after echo failed: {e}"),
            }
        }
        assert!(eof, "no EOF after echo exited");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut reaped = None;
        while Instant::now() < deadline {
            reaped = pty.try_reap();
            if reaped.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(reaped.is_some(), "child was never reaped");
    }

    #[test]
    fn winsize_is_visible_to_stty() {
        let pty = Pty::spawn("/bin/sh", &[], 80, 24).unwrap();
        // `stty size` prints "<rows> <cols>".
        pty.write(b"stty size\n").unwrap();
        let out = read_until(&pty, b"24 80", Duration::from_secs(5));
        assert!(
            out.windows(5).any(|w| w == b"24 80"),
            "stty did not report 24 80: {out:?}"
        );
        // Resize: the child sees the new size after SIGWINCH.
        pty.set_winsize(100, 40).unwrap();
        pty.write(b"stty size\n").unwrap();
        let out = read_until(&pty, b"40 100", Duration::from_secs(5));
        assert!(
            out.windows(6).any(|w| w == b"40 100"),
            "stty did not report 40 100 after resize: {out:?}"
        );
        pty.write(b"exit\n").unwrap();
    }

    #[test]
    fn ctrl_c_interrupts_a_foreground_sleep() {
        let pty = Pty::spawn("/bin/sh", &[], 80, 24).unwrap();
        pty.write(b"sleep 60\n").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        // Ctrl-C (0x03) goes through the line discipline as
        // SIGINT to the foreground process group — the shell
        // stays up, the sleep dies.
        pty.write(&[0x03]).unwrap();
        // Prove the sleep is gone: ask the shell for a marker.
        // If the sleep were still running, the printf would be
        // queued behind it for 60 s and no marker would appear
        // within the timeout. The marker is `printf 'A\nB\n'`
        // and the needle is "\r\nB\r\n": the input echo
        // contains the *literal* characters `\` `n`, so only
        // the command's real output can produce a CR-LF before
        // the B — and the prompt character ($ for a user, # for
        // root) never enters into it.
        pty.write(b"printf 'A\\nB\\n'\n").unwrap();
        let out = read_until(&pty, b"\r\nB\r\n", Duration::from_secs(5));
        assert!(
            out.windows(5).any(|w| w == b"\r\nB\r\n"),
            "shell did not answer after Ctrl-C: {out:?}"
        );
        // And the shell itself is still alive.
        assert!(pty.try_reap().is_none(), "the shell died with the sleep");
        pty.write(b"exit\n").unwrap();
    }
}
