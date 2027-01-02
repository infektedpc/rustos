//! `rustos-run` — run a RustOS image under QEMU.
//!
//! Headless test tool: QEMU provides the display and serial
//! console; this binary checks the boot marker and reports.

use rustos_runner::{check_qemu, parse_run_args, run_image};
use std::process::ExitCode;

/// Return the runner's help text.
/// Headless tool; it boots images under QEMU so the UI can be
/// exercised.
fn usage() -> &'static str {
    "rustos-run — run a RustOS image under QEMU\n\n\
     USAGE:\n  \
     rustos-run check\n  \
     rustos-run run --image <disk.img> [--timeout 10] [--serial-log out.log] \\\n      \
     [--marker \"KERNEL OK\"] [--qemu qemu-system-x86_64] \\\n      \
     [--ovmf] [--ovmf-code <OVMF_CODE_4M.fd>] [--ovmf-vars <OVMF_VARS.fd>]\n\n\
     Without --ovmf QEMU boots with SeaBIOS (no firmware drives).\n  \
     With --ovmf it boots UEFI: q35 machine, the CODE file as a\n  \
     read-only pflash drive and the VARS file as a writable pflash\n  \
     drive. Defaults are the Debian paths\n  \
     /usr/share/OVMF/OVMF_CODE_4M.fd and /usr/share/OVMF/OVMF_VARS_4M.fd;\n  \
     the VARS file is copied to a fresh temp file per boot, never\n  \
     booted from in place. Install with: sudo apt install ovmf\n"
}

/// Dispatch `check` (QEMU present?) and `run` (boot an image, watch
/// for the marker).
/// Headless; QEMU provides the display.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprint!("{}", usage());
        return ExitCode::from(2);
    }
    match args[1].as_str() {
        "check" => {
            let qemu = args.get(2).cloned().unwrap_or_else(|| "qemu-system-x86_64".to_string());
            let c = check_qemu(&qemu);
            if c.found {
                println!("QEMU found: {}", c.path.unwrap_or(qemu));
                if let Some(v) = c.version {
                    println!("version: {}", v);
                }
                ExitCode::SUCCESS
            } else {
                eprintln!("QEMU not found: '{}' is not on PATH.", qemu);
                eprintln!("{}", c.install_hint);
                ExitCode::from(2)
            }
        }
        "run" => match parse_run_args(&args[2..]) {
            Err(e) => {
                eprintln!("error: {}", e);
                eprint!("{}", usage());
                ExitCode::from(2)
            }
            Ok(opts) => {
                // Friendly pre-flight: missing QEMU gets the install
                // hint before we attempt anything.
                if rustos_runner::find_on_path(&opts.qemu).is_none()
                    && !std::path::Path::new(&opts.qemu).exists()
                {
                    eprintln!(
                        "error: QEMU binary '{}' not found on PATH.\n{}",
                        opts.qemu,
                        rustos_runner::INSTALL_HINT
                    );
                    return ExitCode::from(2);
                }
                let outcome = run_image(&opts);
                println!("{}", outcome.describe());
                println!("serial log: {}", opts.serial_log.display());
                ExitCode::from(outcome.exit_code() as u8)
            }
        },
        "-h" | "--help" | "help" => {
            print!("{}", usage());
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("error: unknown subcommand '{}'", other);
            eprint!("{}", usage());
            ExitCode::from(2)
        }
    }
}
