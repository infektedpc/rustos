//! `fd-probe` — diagnostic helper for the capability model.
//!
//! Reads the named file descriptors fully and writes what each one
//! yields into an output file:
//!
//! ```text
//! fd-probe <fd> <output> [<fd> <output> ...]
//! ```
//!
//! It exists so a test (or a human) can prove a service really
//! received a working fd: give a service a `DeviceAccess` capability
//! for a file with known content, run `fd-probe 3 /tmp/out`, and the
//! content must appear in `/tmp/out`. The supervisor passes the
//! `DeviceAccess` entries of a service at fds 3, 4, 5, ... in
//! manifest order (see the README), so fd 3 is the first
//! capability, fd 4 the second, and so on. Exit 0 when every fd was
//! read and written; non-zero (with the error on stderr) otherwise.

use std::io::Read;
use std::os::unix::io::FromRawFd;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || !args.len().is_multiple_of(2) {
        eprintln!("usage: fd-probe <fd> <output> [<fd> <output> ...]");
        return ExitCode::from(2);
    }
    let (pairs, _) = args.as_chunks::<2>();
    for pair in pairs {
        let fd_num: std::os::unix::io::RawFd = match pair[0].parse() {
            Ok(n) => n,
            Err(_) => {
                eprintln!("fd-probe: bad fd number: {}", pair[0]);
                return ExitCode::from(2);
            }
        };
        let out_path = &pair[1];
        // SAFETY: the caller names an fd this process owns (the
        // supervisor passed it down). `from_raw_fd` takes ownership,
        // so the fd closes when `file` drops — which is fine, the
        // probe is done with it.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd_num) };
        let mut contents = Vec::new();
        if let Err(e) = file.read_to_end(&mut contents) {
            eprintln!("fd-probe: cannot read fd {fd_num}: {e}");
            return ExitCode::from(1);
        }
        match std::fs::write(out_path, &contents) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("fd-probe: cannot write {out_path}: {e}");
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}
