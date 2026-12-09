//! `seat-request` — ask the seat daemon for a device fd, or run a
//! session command.
//!
//! The client side of the seat protocol, for the compositor and for
//! smoke-testing the daemon by hand:
//!
//! ```text
//! seat-request [--socket <path>] [device]
//! seat-request [--socket <path>] switch <name> | create <name> | end <name>
//! seat-request [--socket <path>] session | sessions
//! ```
//!
//! Defaults: socket `/run/seat.sock`, device `gpu`. On success a
//! device request prints the received fd number and its kind; a
//! session command prints the daemon's reply (`switched to
//! session tty1`, the active session name, the session list).
//! Either way the exit code is 0; on failure it prints the
//! daemon's error message and exits 1. The fd is closed on exit —
//! this tool proves the handoff works, it does not keep the
//! device.

use rust_init::seat::{request_device_fd, seat_command, DEFAULT_SEAT_SOCKET_PATH};
use std::os::unix::io::AsRawFd;
use std::process::ExitCode;

fn usage() -> ! {
    eprintln!(
        "usage: seat-request [--socket <path>] [device]\n\
         \x20      seat-request [--socket <path>] switch <name> | create <name> | end <name>\n\
         \x20      seat-request [--socket <path>] session | sessions\n\
         defaults: socket {DEFAULT_SEAT_SOCKET_PATH}, device gpu"
    );
    std::process::exit(2);
}

/// True for the first positionals that are session commands rather
/// than device names.
fn is_command(word: &str) -> bool {
    matches!(word, "switch" | "create" | "end" | "session" | "sessions")
}

fn device(socket_path: &str, name: &str) -> ExitCode {
    match request_device_fd(socket_path, name) {
        Ok(fd) => {
            println!(
                "received fd {} for {name} from {socket_path}",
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

fn command(socket_path: &str, line: &str) -> ExitCode {
    match seat_command(socket_path, line) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("seat-request: {e}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let mut socket_path = DEFAULT_SEAT_SOCKET_PATH.to_string();
    let mut positionals: Vec<String> = Vec::new();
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
            other => positionals.push(other.to_string()),
        }
    }
    let args: Vec<&str> = positionals.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] => device(&socket_path, "gpu"),
        [name] if !is_command(name) => device(&socket_path, name),
        ["switch", name] => command(&socket_path, &format!("switch {name}")),
        ["create", name] => command(&socket_path, &format!("create {name}")),
        ["end", name] => command(&socket_path, &format!("end {name}")),
        ["session"] => command(&socket_path, "session"),
        ["sessions"] => command(&socket_path, "sessions"),
        _ => usage(),
    }
}
