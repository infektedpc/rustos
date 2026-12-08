//! Signal handling via signalfd (spec prototype §3a).
//!
//! Traditional init systems use global variables inside POSIX signal
//! handlers (unsafe and racy). Blocking SIGCHLD, SIGTERM and SIGINT
//! and routing them through signalfd turns signals into a readable
//! file descriptor that fits cleanly into the single-threaded epoll
//! loop.
//!
//! One deviation from the spec prototype, forced by the crates: the
//! spec calls `rustix::signal::signalfd`, but rustix does not
//! implement signalfd at all — it is `not_implemented!` in both
//! rustix 0.38 and rustix 1.x (verified against the vendored sources
//! in the local cargo registry). So this module uses `nix`, the other
//! crate in the spec's table ("rustix, nix"), for the signalfd half
//! only. Everything else stays on rustix.

use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};

/// What the supervisor should do when a signal arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalAction {
    /// A child exited: reap it (and restart it if its policy says so).
    Reap,
    /// Graceful shutdown: terminate services, then power off.
    Shutdown,
    /// Anything else: ignore.
    Ignore,
}

/// Map a raw signal number (as read from signalfd) to an action.
pub fn signal_action(signo: i32) -> SignalAction {
    if signo == Signal::SIGCHLD as i32 {
        SignalAction::Reap
    } else if signo == Signal::SIGTERM as i32 || signo == Signal::SIGINT as i32 {
        SignalAction::Shutdown
    } else {
        SignalAction::Ignore
    }
}

/// Block SIGCHLD/SIGTERM/SIGINT and return a non-blocking, cloexec
/// signalfd for them.
pub fn setup_signalfd() -> nix::Result<SignalFd> {
    let mut mask = SigSet::empty();
    mask.add(Signal::SIGCHLD); // Reap zombies & detect service crashes
    mask.add(Signal::SIGTERM); // Graceful reboot
    mask.add(Signal::SIGINT); // Ctrl+Alt+Del / graceful shutdown

    // Block standard async signal delivery so signalfd receives them cleanly.
    mask.thread_block()?;

    // Create a non-blocking file descriptor for epoll.
    SignalFd::with_flags(&mask, SfdFlags::SFD_NONBLOCK | SfdFlags::SFD_CLOEXEC)
}

/// Drain all pending signals from the signalfd, returning their raw
/// signal numbers (`ssi_signo`). Non-blocking: an empty vec means
/// nothing was pending.
pub fn read_signals(sfd: &SignalFd) -> nix::Result<Vec<i32>> {
    let mut out = Vec::new();
    while let Some(info) = sfd.read_signal()? {
        out.push(info.ssi_signo as i32);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_action_maps_the_three_signals() {
        assert_eq!(signal_action(Signal::SIGCHLD as i32), SignalAction::Reap);
        assert_eq!(
            signal_action(Signal::SIGTERM as i32),
            SignalAction::Shutdown
        );
        assert_eq!(signal_action(Signal::SIGINT as i32), SignalAction::Shutdown);
        assert_eq!(signal_action(Signal::SIGUSR1 as i32), SignalAction::Ignore);
        assert_eq!(signal_action(0), SignalAction::Ignore);
    }
}
