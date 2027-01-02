//! `rustos-toolchain` — command line front end.
//!
//! Subcommands:
//!
//! * `check`   — report on the RustOS build environment, exit 0 when OK.
//! * `doctor`  — like `check`, plus actionable fix-it advice.
//! * `install` — run the `rustup` commands that install what is missing
//!   (`--dry-run` prints them instead of running them).
//!
//! Flags: `--json` (machine-readable report), `--help`, `--version`.

use rustos_toolchain::{check_environment, doctor_advice, install_missing, to_json, to_plain};
use std::env;
use std::process::ExitCode;

const USAGE: &str = "\
rustos-toolchain — check/install the toolchain for building a Rust OS

USAGE:
    rustos-toolchain <check|doctor|install> [--json] [--dry-run]
    rustos-toolchain --help
    rustos-toolchain --version

SUBCOMMANDS:
    check    Report rustc/cargo, required targets and components, host tools.
             Exits 0 when everything required is present, 1 otherwise.
    doctor   Like check, plus advice on how to fix each problem.
    install  Install the missing targets/components with rustup, then
             re-check and print the new report.

FLAGS:
    --json     Print the report as JSON (check/doctor).
    --dry-run  With install: print the rustup commands instead of running them.
";

/// Dispatch check/doctor/install for the build environment.
/// Headless developer tool; no UI surface.
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") || args.is_empty() {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("rustos-toolchain {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let json = args.iter().any(|a| a == "--json");
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let subcommand = args.iter().find(|a| !a.starts_with('-'));

    match subcommand.map(String::as_str) {
        Some("check") => {
            let report = check_environment();
            if json {
                println!("{}", to_json(&report));
            } else {
                print!("{}", to_plain(&report));
            }
            if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("doctor") => {
            let report = check_environment();
            if json {
                println!("{}", to_json(&report));
            } else {
                print!("{}", to_plain(&report));
                let advice = doctor_advice(&report);
                if !advice.is_empty() {
                    println!("advice:");
                    for item in advice {
                        println!("  - {item}");
                    }
                }
            }
            if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("install") => {
            let report = check_environment();
            if report.ok {
                println!("Nothing to install: every required target and component is present.");
                return ExitCode::SUCCESS;
            }
            let steps = install_missing(&report, dry_run);
            let mut all_ok = true;
            for step in &steps {
                println!("$ {}", step.command.join(" "));
                if !step.output.is_empty() {
                    println!("{}", step.output);
                }
                if !step.success {
                    all_ok = false;
                }
            }
            if dry_run {
                println!("(dry run — nothing was installed)");
                return ExitCode::SUCCESS;
            }
            if !all_ok {
                eprintln!("rustos-toolchain: one or more install steps failed.");
                return ExitCode::FAILURE;
            }
            let after = check_environment();
            if json {
                println!("{}", to_json(&after));
            } else {
                print!("{}", to_plain(&after));
            }
            if after.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some(other) => {
            eprintln!("rustos-toolchain: unknown subcommand `{other}`\n{USAGE}");
            ExitCode::FAILURE
        }
        None => {
            eprintln!("rustos-toolchain: no subcommand given\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
