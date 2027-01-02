//! `rust-initramfs` — build and check the RustOS Linux-target initramfs.
//!
//! ```text
//! rust-initramfs build --rootfs <dir> --out <initramfs.cpio>
//! rust-initramfs check --rootfs <dir>
//! rust-initramfs check --archive <initramfs.cpio>
//! rust-initramfs list --archive <initramfs.cpio>
//! ```
//!
//! `build` validates first: errors (a missing or dynamically
//! linked `/init` or `/bin/sh`) stop the build, warnings (a
//! missing desktop binary or manifest) are printed and the
//! build continues. The archive is an uncompressed `newc`
//! cpio — the kernel accepts it via `-initrd` as-is; `gzip -9`
//! it afterwards if size matters.

use rust_initramfs::{
    build_archive, elf_linkage, parse_cpio, validate_entries, validate_rootfs, ElfLinkage,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "rust-initramfs — build and check the RustOS Linux-target initramfs

Usage:
  rust-initramfs build --rootfs <dir> --out <initramfs.cpio>
  rust-initramfs check --rootfs <dir>
  rust-initramfs check --archive <initramfs.cpio>
  rust-initramfs list --archive <initramfs.cpio>

build validates the rootfs first: a missing or dynamically
linked /init or /bin/sh stops the build; a missing desktop
binary or service manifest is a warning, not an error.
The archive is uncompressed newc cpio (the kernel accepts it
via -initrd as-is). See rust-initramfs/README.md for the
rootfs layout and how to get a static BusyBox.";

/// Print rootfs validation warnings then errors to stderr.
/// Headless build tool.
fn print_validation(errors: &[String], warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    for error in errors {
        eprintln!("error: {error}");
    }
}

/// Return the value following `flag` in `args`, if present.
/// Headless argument helper.
fn opt_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

/// Validate the rootfs and pack it into a `newc` cpio initramfs.
/// Headless; the archive carries the UI session binaries.
fn run_build(rootfs: &Path, out: &Path) -> ExitCode {
    let validation = match validate_rootfs(rootfs) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: cannot read rootfs {}: {e}", rootfs.display());
            return ExitCode::from(1);
        }
    };
    print_validation(&validation.errors, &validation.warnings);
    if !validation.is_ok() {
        eprintln!(
            "refusing to build: {} error(s) — fix the rootfs and run `check` again",
            validation.errors.len()
        );
        return ExitCode::from(1);
    }
    let bytes = match build_archive(rootfs) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: cannot build archive: {e}");
            return ExitCode::from(1);
        }
    };
    let entries = parse_cpio(&bytes).expect("a just-built archive parses back");
    if let Err(e) = fs::write(out, &bytes) {
        eprintln!("error: cannot write {}: {e}", out.display());
        return ExitCode::from(1);
    }
    println!(
        "initramfs: {} entries, {} bytes -> {}",
        entries.len(),
        bytes.len(),
        out.display()
    );
    ExitCode::SUCCESS
}

/// Validate a rootfs directory without packing it.
/// Headless.
fn run_check_rootfs(rootfs: &Path) -> ExitCode {
    let validation = match validate_rootfs(rootfs) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: cannot read rootfs {}: {e}", rootfs.display());
            return ExitCode::from(1);
        }
    };
    print_validation(&validation.errors, &validation.warnings);
    if validation.is_ok() {
        println!("ok: {} is a valid initramfs rootfs", rootfs.display());
        ExitCode::SUCCESS
    } else {
        eprintln!("{} error(s)", validation.errors.len());
        ExitCode::from(1)
    }
}

/// Validate a packed initramfs archive.
/// Headless.
fn run_check_archive(archive: &Path) -> ExitCode {
    let bytes = match fs::read(archive) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: cannot read {}: {e}", archive.display());
            return ExitCode::from(1);
        }
    };
    let entries = match parse_cpio(&bytes) {
        Ok(e) => e,
        Err(e) => {
            eprintln!(
                "error: {} is not a valid newc cpio archive: {e}",
                archive.display()
            );
            return ExitCode::from(1);
        }
    };
    let validation = validate_entries(&entries);
    print_validation(&validation.errors, &validation.warnings);
    if validation.is_ok() {
        println!(
            "ok: {} is a valid initramfs ({} entries)",
            archive.display(),
            entries.len()
        );
        ExitCode::SUCCESS
    } else {
        eprintln!("{} error(s)", validation.errors.len());
        ExitCode::from(1)
    }
}

/// List the entries in a packed initramfs archive.
/// Headless.
fn run_list(archive: &Path) -> ExitCode {
    let bytes = match fs::read(archive) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: cannot read {}: {e}", archive.display());
            return ExitCode::from(1);
        }
    };
    let entries = match parse_cpio(&bytes) {
        Ok(e) => e,
        Err(e) => {
            eprintln!(
                "error: {} is not a valid newc cpio archive: {e}",
                archive.display()
            );
            return ExitCode::from(1);
        }
    };
    for entry in &entries {
        let kind = if entry.is_dir() {
            "d"
        } else if entry.is_symlink() {
            "l"
        } else {
            "-"
        };
        let target = entry
            .target
            .as_ref()
            .map(|t| format!(" -> {t}"))
            .unwrap_or_default();
        let linkage = if entry.is_file() && entry.mode & 0o111 != 0 {
            match elf_linkage(&entry.data) {
                ElfLinkage::Static => " [static ELF]".to_string(),
                ElfLinkage::Dynamic(interp) => format!(" [dynamic ELF, {interp}]"),
                ElfLinkage::NotElf => String::new(),
            }
        } else {
            String::new()
        };
        println!(
            "{kind}{:o} {:>8} {}{target}{linkage}",
            entry.mode & 0o7777,
            entry.data.len(),
            entry.name
        );
    }
    ExitCode::SUCCESS
}

/// Dispatch build/check/list for the initramfs.
/// Headless; no UI surface.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().cloned() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if command == "--help" || command == "-h" || command == "help" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let rootfs = opt_value(&args, "--rootfs").map(PathBuf::from);
    let archive = opt_value(&args, "--archive").map(PathBuf::from);
    let out = opt_value(&args, "--out").map(PathBuf::from);
    match command.as_str() {
        "build" => match (rootfs, out) {
            (Some(root), Some(out)) => run_build(&root, &out),
            _ => {
                eprintln!("build needs --rootfs <dir> --out <file>\n{USAGE}");
                ExitCode::from(2)
            }
        },
        "check" => match (rootfs, archive) {
            (Some(root), None) => run_check_rootfs(&root),
            (None, Some(archive)) => run_check_archive(&archive),
            _ => {
                eprintln!("check needs exactly one of --rootfs <dir> or --archive <file>\n{USAGE}");
                ExitCode::from(2)
            }
        },
        "list" => match archive {
            Some(archive) => run_list(&archive),
            None => {
                eprintln!("list needs --archive <file>\n{USAGE}");
                ExitCode::from(2)
            }
        },
        other => {
            eprintln!("unknown command {other:?}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
