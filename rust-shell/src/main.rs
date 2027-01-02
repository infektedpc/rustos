//! `rust-shell` — the RustOS launcher binary.
//!
//! ```text
//! rust-shell [--socket <wayland-socket>] [--supervisor <initctl-socket>]
//!            [--manifest <services.toml>] [--width <px>] [--height <px>]
//! ```
//!
//! Defaults: the Wayland socket is `$XDG_RUNTIME_DIR/wayland-0`
//! (or `/run/wayland-0` when unset — the same default the
//! compositor serves on), the supervisor socket is
//! `/run/rust-init.sock`, the window is 640x400. `--manifest` is
//! only a fallback for the app list when the supervisor cannot
//! be reached; when the supervisor answers, its `Status` is the
//! source of truth.
//!
//! Runs until Esc or a disconnect. Exit code 0 on a clean quit,
//! non-zero with the reason on stderr otherwise.

use rust_shell::{run, ShellOptions};

/// Print the launcher command line to stderr and exit 2.
/// Headless: the launcher window itself is drawn by
/// `rust_shell::run`.
fn usage() -> ! {
    eprintln!(
        "usage: rust-shell [--socket <wayland-socket>] [--supervisor <initctl-socket>] [--manifest <services.toml>] [--width <px>] [--height <px>]"
    );
    std::process::exit(2);
}

/// Parse launcher flags, validate the window size, and run the
/// launcher UI (service list the operator launches from) until Esc or
/// disconnect.
fn main() {
    let mut opts = ShellOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => opts.wayland_socket = args.next().unwrap_or_else(|| usage()),
            "--supervisor" => opts.supervisor_socket = args.next().unwrap_or_else(|| usage()),
            "--manifest" => opts.manifest = Some(args.next().unwrap_or_else(|| usage())),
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
            other => {
                println!("[shell] Ignoring unknown argument: {other}");
            }
        }
    }
    if opts.width <= 0 || opts.height <= 0 {
        eprintln!("[shell] window must be at least 1x1");
        std::process::exit(2);
    }
    match run(opts, None) {
        Ok(()) => {
            println!("[shell] quit");
        }
        Err(e) => {
            eprintln!("[shell] {e}");
            std::process::exit(1);
        }
    }
}
