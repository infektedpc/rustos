//! `rust-terminal` — the RustOS terminal binary.
//!
//! ```text
//! rust-terminal [--socket <wayland-socket>] [--width <px>] [--height <px>]
//!               [program [args...]]
//! ```
//!
//! Defaults: the Wayland socket is `$XDG_RUNTIME_DIR/wayland-0`
//! (or `/run/wayland-0` when unset — the same default the
//! compositor serves on), the window is 640x400, the program is
//! `/bin/sh`. Everything after the flags is the command: its
//! program plus arguments, run in a pty as a session leader
//! with the slave as its controlling terminal.
//!
//! Runs until the child exits (type `exit` in the shell) or a
//! disconnect. Exit code 0 on a clean quit, non-zero with the
//! reason on stderr otherwise.

use rust_terminal::{run, TerminalOptions};

/// Print the terminal command line to stderr and exit 2.
/// Headless: the terminal window itself is drawn by
/// `rust_terminal::run`.
fn usage() -> ! {
    eprintln!(
        "usage: rust-terminal [--socket <wayland-socket>] [--width <px>] [--height <px>] [program [args...]]"
    );
    std::process::exit(2);
}

/// Parse terminal flags and the optional program, then run the
/// terminal UI hosting that program in a PTY until the child exits.
fn main() {
    let mut opts = TerminalOptions::default();
    let mut args = std::env::args().skip(1);
    let mut command: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        if !command.is_empty() {
            // Everything after the program is its argument.
            command.push(arg);
            continue;
        }
        match arg.as_str() {
            "--socket" => opts.wayland_socket = args.next().unwrap_or_else(|| usage()),
            "--width" => {
                opts.width = args
                    .next()
                    .unwrap_or_else(|| usage())
                    .parse()
                    .unwrap_or_else(|_| usage());
            }
            "--height" => {
                opts.height = args
                    .next()
                    .unwrap_or_else(|| usage())
                    .parse()
                    .unwrap_or_else(|_| usage());
            }
            "--help" | "-h" => usage(),
            other if other.starts_with("--") => {
                println!("[terminal] Ignoring unknown argument: {other}");
            }
            program => command.push(program.to_string()),
        }
    }
    if !command.is_empty() {
        opts.program = command.remove(0);
        opts.args = command;
    }
    if opts.width <= 0 || opts.height <= 0 {
        eprintln!("[terminal] window must be at least 1x1");
        std::process::exit(2);
    }
    match run(opts, None) {
        Ok(()) => {
            println!("[terminal] child exited");
        }
        Err(e) => {
            eprintln!("[terminal] {e}");
            std::process::exit(1);
        }
    }
}
