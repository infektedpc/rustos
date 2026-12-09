//! `rust-seat` — the seat daemon (spec Part 2 Stage 2 + Part 3b).
//!
//! Opens the GPU node and the input nodes and serves their file
//! descriptors over a Unix socket (SCM_RIGHTS) to the compositor, so
//! the compositor can run unprivileged. A normal supervised service:
//! list it in a manifest and manage it with initctl like any other.
//!
//! ```text
//! rust-seat [--socket <path>] [--gpu <path>] [--input <path>]...
//!          [--console <path> | --no-vt]
//! ```
//!
//! Defaults: socket `/run/seat.sock`, GPU `/dev/dri/card0`, no
//! input nodes, VT console `/dev/tty0`. A node that cannot be
//! opened (missing hardware, no permission, not a real device) is
//! a warning, never fatal — the daemon still starts and serves the
//! devices it does have. The socket bind failing is fatal (exit
//! 1): without its socket the daemon is useless, and the
//! supervisor restarts it per policy. A missing VT console only
//! disables VT detection (a warning at startup): session switches
//! still work over the socket command.
//!
//! SIGTERM/SIGINT shut it down cleanly: DRM master is dropped,
//! input fds are revoked, the socket file is unlinked, exit 0. A
//! SIGKILL skips that path, but the kernel releases the master when
//! the fd closes anyway, so that is safe too.

use rust_init::seat::{
    SeatConfig, SeatDaemon, DEFAULT_CONSOLE_PATH, DEFAULT_GPU_PATH, DEFAULT_SEAT_SOCKET_PATH,
};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by the SIGTERM/SIGINT handler; the daemon's accept loop
/// notices it within ~100 ms and shuts down cleanly.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: std::os::raw::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() -> Result<(), String> {
    use nix::sys::signal::{signal, SigHandler, Signal};
    // SAFETY: `handle_signal` only stores to an AtomicBool, which is
    // async-signal-safe.
    unsafe {
        signal(Signal::SIGTERM, SigHandler::Handler(handle_signal))
            .map_err(|e| format!("cannot install SIGTERM handler: {e}"))?;
        signal(Signal::SIGINT, SigHandler::Handler(handle_signal))
            .map_err(|e| format!("cannot install SIGINT handler: {e}"))?;
    }
    Ok(())
}

fn parse_args() -> Result<SeatConfig, String> {
    let mut config = SeatConfig::default();
    let mut args = std::env::args().skip(1);
    let mut inputs: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                config.socket_path = args.next().ok_or("--socket needs a path")?;
            }
            "--gpu" => {
                config.gpu_path = args.next().ok_or("--gpu needs a path")?;
            }
            "--input" => {
                inputs.push(args.next().ok_or("--input needs a path")?);
            }
            "--console" => {
                config.console_path = Some(args.next().ok_or("--console needs a path")?);
            }
            "--no-vt" => {
                config.console_path = None;
            }
            "--help" | "-h" => {
                println!(
                    "usage: rust-seat [--socket <path>] [--gpu <path>] [--input <path>]... [--console <path> | --no-vt]\n\
                     defaults: socket {DEFAULT_SEAT_SOCKET_PATH}, gpu {DEFAULT_GPU_PATH}, console {DEFAULT_CONSOLE_PATH}"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    config.input_paths = inputs;
    Ok(config)
}

fn main() -> ExitCode {
    let config = match parse_args() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("[seat] {e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = install_signal_handlers() {
        eprintln!("[seat] {e}");
        return ExitCode::from(2);
    }
    let mut daemon = match SeatDaemon::new(config) {
        Ok(daemon) => daemon,
        Err(e) => {
            eprintln!("[seat] fatal: {e}");
            return ExitCode::from(1);
        }
    };
    println!("[seat] serving devices on {}", daemon.socket_path());
    daemon.run(&SHUTDOWN);
    ExitCode::SUCCESS
}
