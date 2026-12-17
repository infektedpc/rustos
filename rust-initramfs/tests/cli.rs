//! End-to-end tests for the `rust-initramfs` binary: build a
//! rootfs in a temp dir, `check` it, `build` an archive from
//! it, `check` and `list` the archive. The fixture's `/init`
//! and `/bin/sh` are the test binary itself is *not* used —
//! instead a minimal static ELF is written by hand, so the
//! test does not depend on how the host links its binaries.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rust-initramfs"))
}

fn temp_root() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "rust-initramfs-cli-test-{}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A minimal static ELF64, as in the lib tests.
fn fake_static_elf() -> Vec<u8> {
    let mut bytes = vec![0u8; 64];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 56]); // one PT_LOAD
    bytes
}

fn good_rootfs() -> PathBuf {
    let root = temp_root();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/rust-init"), fake_static_elf()).unwrap();
    fs::write(root.join("bin/busybox"), fake_static_elf()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        symlink("bin/rust-init", root.join("init")).unwrap();
        symlink("busybox", root.join("bin/sh")).unwrap();
        for path in ["bin/rust-init", "bin/busybox"] {
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    root
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin()).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn check_build_and_list_round_trip() {
    let root = good_rootfs();
    let archive = root.join("initramfs.cpio");

    let (code, stdout, _) = run(&["check", "--rootfs", root.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}");
    assert!(stdout.contains("ok"));

    let (code, stdout, _) = run(&[
        "build",
        "--rootfs",
        root.to_str().unwrap(),
        "--out",
        archive.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "stdout: {stdout}");
    assert!(stdout.contains("entries"));
    assert!(archive.is_file());

    let (code, stdout, _) = run(&["check", "--archive", archive.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}");
    assert!(stdout.contains("ok"));

    let (code, stdout, _) = run(&["list", "--archive", archive.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}");
    assert!(stdout.contains("init"));
    assert!(stdout.contains("bin/sh"));
    assert!(stdout.contains("[static ELF]"));

    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn check_fails_without_a_shell() {
    let root = good_rootfs();
    fs::remove_file(root.join("bin/sh")).unwrap();
    let (code, _, stderr) = run(&["check", "--rootfs", root.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert!(stderr.contains("/bin/sh"), "stderr: {stderr}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn build_refuses_an_invalid_rootfs() {
    let root = temp_root();
    let archive = root.join("initramfs.cpio");
    let (code, _, stderr) = run(&[
        "build",
        "--rootfs",
        root.to_str().unwrap(),
        "--out",
        archive.to_str().unwrap(),
    ]);
    assert_eq!(code, 1);
    assert!(stderr.contains("refusing to build"), "stderr: {stderr}");
    assert!(!archive.exists(), "no archive must be written on failure");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn help_and_unknown_commands() {
    let (code, stdout, _) = run(&["--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("Usage"));
    let (code, _, _) = run(&["frobnicate"]);
    assert_eq!(code, 2);
    let _ = Path::new("unused");
}
