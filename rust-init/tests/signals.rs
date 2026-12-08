//! signalfd wiring: setup + drain mechanics.
//!
//! This file is its own test binary (its own process), so the
//! process-wide signal block `setup_signalfd` performs cannot
//! disturb any other test.
//!
//! NOTE: a positive "SIGCHLD arrives on the signalfd" test cannot
//! live in this process: the test harness runs tests on multiple
//! threads, and a process-directed SIGCHLD can be delivered to any
//! thread that has it unblocked — where the default disposition
//! discards it before the signalfd ever sees it. The real proof
//! that SIGCHLD reaches the signalfd is the end-to-end binary test
//! in `tests/binary.rs`, where `rust-init` runs single-threaded
//! (as PID 1 does) and a killed service is observed restarting.

use nix::sys::signal::Signal;
use rust_init::signals::{read_signals, setup_signalfd, signal_action, SignalAction};

#[test]
fn signalfd_drains_empty_when_nothing_pending() {
    let sfd = setup_signalfd().unwrap();
    // No child spawned, no signals sent: the drain returns empty
    // instead of erroring or blocking.
    assert!(read_signals(&sfd).unwrap().is_empty());
}

#[test]
fn signal_action_mapping() {
    assert_eq!(signal_action(Signal::SIGCHLD as i32), SignalAction::Reap);
    assert_eq!(
        signal_action(Signal::SIGTERM as i32),
        SignalAction::Shutdown
    );
    assert_eq!(signal_action(Signal::SIGINT as i32), SignalAction::Shutdown);
}
