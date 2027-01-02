//! `rust-files` — the RustOS file manager binary.
//!
//! ```text
//! rust-files [--socket <wayland-socket>] [--width <px>] [--height <px>]
//!            [start-dir]
//! ```
//!
//! Defaults: the Wayland socket is `$XDG_RUNTIME_DIR/wayland-0`
//! (or `/run/wayland-0` when unset — the same default the
//! compositor serves on), the window is 640x400, the start
//! directory is `$HOME` (or `/` when unset). A start directory
//! that does not exist falls back to `/` with a status note.
//!
//! Runs until Esc or a disconnect. Exit code 0 on a clean
//! quit, non-zero with the reason on stderr otherwise.

use std::path::PathBuf;

use rust_files::{run, FilesOptions};

/// Print the file-manager command line to stderr and exit 2.
/// Headless: the file-manager window itself is drawn by
/// `rust_files::run`.
fn usage() -> ! {
    eprintln!(
        "usage: rust-files [--socket <wayland-socket>] [--width <px>] [--height <px>] [start-dir]"
    );
    std::process::exit(2);
}

/// Parse file-manager flags and start directory, then run the
/// file-manager UI until Esc or disconnect.
fn main() {
    let mut opts = FilesOptions::default();
    let mut start_dir: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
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
                println!("[files] Ignoring unknown argument: {other}");
            }
            dir => {
                if start_dir.is_some() {
                    usage();
                }
                start_dir = Some(PathBuf::from(dir));
            }
        }
    }
    if let Some(dir) = start_dir {
        opts.start_dir = dir;
    }
    if opts.width <= 0 || opts.height <= 0 {
        eprintln!("[files] window must be at least 1x1");
        std::process::exit(2);
    }
    match run(opts, None) {
        Ok(()) => {
            println!("[files] quit");
        }
        Err(e) => {
            eprintln!("[files] {e}");
            std::process::exit(1);
        }
    }
}
