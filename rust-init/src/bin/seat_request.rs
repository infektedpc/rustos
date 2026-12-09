//! `seat-request` — ask the seat daemon for a device fd.
//!
//! The client side of the seat protocol, for the compositor and for
//! smoke-testing the daemon by hand:
//!
//! ```text
//! seat-request [--socket <path>] <device>
//! ```
//!
//! Defaults: socket `/run/seat.sock`, device `gpu`. On success it
//! prints the received fd number and its kind and exits 0; on
//! failure it prints the daemon's error message and exits 1. The
//! fd is closed on exit — this tool proves the handoff works, it
//! does not keep the device.

use rust_init::seat::{request_device_fd, DEFAULT_SEAT_SOCKET_PATH};
use std::process::ExitCode;

fn usage() -> ! {
    eprintln!(
        "usage: seat-request [--socket <path>] [device]\n\
         defaults: socket {DEFAULT_SEAT_SOCKET_PATH}, device gpu"
    );
    std::process::exit(2);
}

fn main() -> ExitCode {
    let mut socket_path = DEFAULT_SEAT_SOCKET_PATH.to_string();
    let mut device = "gpu".to_string();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                socket_path = args.next().unwrap_or_else(|| usage());
            }
            "--help" | "-h" => usage(),
            other if other.starts_with('-') => {
                eprintln!("seat-request: unknown argument: {other}");
                usage();
            }
            other => device = other.to_string(),
        }
    }
    match request_device_fd(&socket_path, &device) {
        Ok(fd) => {
            use std::os::unix::io::AsRawFd;
            println!(
                "received fd {} for {device} from {socket_path}",
                fd.as_raw_fd()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("seat-request: {e}");
            ExitCode::from(1)
        }
    }
}
