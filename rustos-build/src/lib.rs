//! rustos-build: the RustOS orchestrator (xtask).
//!
//! Discovers the sibling RustOS repos under a root directory, runs
//! `cargo test` in each in dependency order, builds the kernel and
//! a disk image, and prints a per-repo summary table. Missing repos
//! are SKIPPED, never a crash. Std-only.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Sibling repos, in dependency order.
pub const REPO_ORDER: &[&str] = &[
    "rustos-toolchain",
    "rustos-bootloader",
    // The hardware-abstraction layer (Phase 0 of the RISC-V port):
    // core-only traits + types, host-tested — before the kernel,
    // which depends on it.
    "rustos-hal",
    // The framebuffer console (Batch 10): pixel drawing (rustos-fb)
    // plus the terminal layer (rustos-tty) the kernel mirrors its
    // console output through — before the kernel, which depends on
    // both.
    "rustos-fb",
    "rustos-tty",
    "rustos-kernel",
    "rustos-memory",
    "rustos-drivers",
    "rustos-interrupts",
    "rustos-scheduler",
    "rustos-process",
    // The syscall ABI + IPC model (Batch 12): the kernel, libc,
    // and the process model all depend on `rustos-syscall`, and
    // libc + the kernel depend on `rustos-ipc` — before the
    // kernel, which embeds the userspace ELFs (see main.rs).
    "rustos-syscall",
    "rustos-ipc",
    "rustos-nic",
    "rustos-net",
    "rustos-netapps",
    "rustos-storage",
    "rustos-nvme",
    "rustos-usb",
    "rustos-fs",
    "rustos-image",
    "rustos-runner",
    "rustos-shell",
    "rustos-power",
    "rustos-users",
    "rustos-libc",
    // The userspace coreutils library (Batch 14): `ls` / `cat` /
    // `uname` / `clear` over `rustos_libc::Syscalls`, depended on
    // by `rustos-sh` — tested before the shell, which uses it.
    // Lib-only (no binary), so the `build` flow has no allocator
    // check or binary step for it; `cargo test` covers it.
    "rustos-coreutils",
    // The first userspace program (Batch 8): depends on rustos-libc,
    // and the kernel's build.rs embeds its ELF — so it must be
    // built BEFORE the kernel in the `build` flow (see main.rs).
    "rustos-hello",
    // The userspace shell (Batch 9): same shape as rustos-hello —
    // depends on rustos-libc, embedded by the kernel's build.rs,
    // built BEFORE the kernel.
    "rustos-sh",
    // The userspace init / service manager (Batch 13): same shape
    // as rustos-hello and rustos-sh — depends on rustos-libc,
    // embedded by the kernel's build.rs, built BEFORE the kernel.
    // It is the FIRST userspace program the kernel loads, and it
    // spawns the shell and hello itself.
    "rustos-init",
    // The userspace compositor (Desktop Phase 2): same shape as
    // rustos-hello, rustos-sh, and rustos-init — depends on
    // rustos-libc + rustos-fb, embedded by the kernel's build.rs,
    // built BEFORE the kernel. Init spawns it last (after the shell
    // and hello), so it takes pid 6 on riscv64.
    "rustos-compositor",
    // The userspace GUI plumbing library (Desktop Phase 3):
    // font rendering + 2D drawing for userspace clients of the
    // compositor. Lib-only (no binary), so the `build` flow has
    // no allocator check or binary step for it; `cargo test`
    // covers it — tested before the terminal, which uses it.
    "rustos-gui",
    // The terminal app (Desktop Phase 3): same shape as
    // rustos-hello, rustos-sh, rustos-init, and rustos-compositor
    // — depends on rustos-libc + rustos-sh + rustos-gui, embedded
    // by the kernel's build.rs, built BEFORE the kernel. Init
    // spawns it last (after the compositor), so it takes pid 7 on
    // riscv64.
    "rustos-terminal",
    "rustos-installer",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub name: String,
    pub path: PathBuf,
    /// True when the directory exists and contains a Cargo.toml.
    pub present: bool,
}

/// Discover all repos in `REPO_ORDER` under `root`, in that order.
/// A repo counts as present only if `<root>/<name>/Cargo.toml` exists.
pub fn discover_repos(root: &Path) -> Vec<RepoInfo> {
    REPO_ORDER
        .iter()
        .map(|name| {
            let path = root.join(name);
            let present = path.join("Cargo.toml").is_file();
            RepoInfo {
                name: name.to_string(),
                path,
                present,
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepStatus {
    Pass,
    Fail,
    Skipped,
}

impl StepStatus {
    pub fn label(&self) -> &'static str {
        match self {
            StepStatus::Pass => "PASS",
            StepStatus::Fail => "FAIL",
            StepStatus::Skipped => "SKIPPED",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RepoResult {
    pub name: String,
    pub status: StepStatus,
    pub detail: String,
}

impl RepoResult {
    pub fn skipped(name: &str, path: &Path) -> Self {
        Self {
            name: name.to_string(),
            status: StepStatus::Skipped,
            detail: format!("missing: {}", path.display()),
        }
    }
    pub fn pass(name: &str, detail: &str) -> Self {
        Self {
            name: name.to_string(),
            status: StepStatus::Pass,
            detail: detail.to_string(),
        }
    }
    pub fn fail(name: &str, detail: &str) -> Self {
        Self {
            name: name.to_string(),
            status: StepStatus::Fail,
            detail: detail.to_string(),
        }
    }
}

/// Render the summary table. Pure function — unit-tested.
pub fn format_summary(results: &[RepoResult]) -> String {
    let mut out = String::new();
    out.push_str("RustOS build summary\n");
    let name_w = results
        .iter()
        .map(|r| r.name.len())
        .max()
        .unwrap_or(4)
        .max("repo".len());
    out.push_str(&format!(
        "{:<name_w$}  {:<8}  {}\n",
        "repo",
        "status",
        "detail",
        name_w = name_w
    ));
    out.push_str(&format!(
        "{:-<name_w$}  {:-<8}  {:-<6}\n",
        "",
        "",
        "",
        name_w = name_w
    ));
    for r in results {
        out.push_str(&format!(
            "{:<name_w$}  {:<8}  {}\n",
            r.name,
            r.status.label(),
            r.detail,
            name_w = name_w
        ));
    }
    let passed = results.iter().filter(|r| r.status == StepStatus::Pass).count();
    let failed = results.iter().filter(|r| r.status == StepStatus::Fail).count();
    let skipped = results
        .iter()
        .filter(|r| r.status == StepStatus::Skipped)
        .count();
    out.push_str(&format!(
        "total: {}  passed: {}  failed: {}  skipped: {}\n",
        results.len(),
        passed,
        failed,
        skipped
    ));
    out
}

pub fn any_failed(results: &[RepoResult]) -> bool {
    results.iter().any(|r| r.status == StepStatus::Fail)
}

/// The ramdisk seed files (Batch 14): exactly the four files the
/// host shell demo seeds (`rustos-shell`'s `InMemoryFs::seeded`),
/// so the on-box shell answers the same `ls` / `cat` as the demo.
pub const RAMDISK_SEED_FILES: &[(&str, &str)] = &[
    ("/hello.txt", "Hello from RustOS!\n"),
    (
        "/README.txt",
        "RustOS 0.1.0\nA tiny operating system written in Rust.\nTry: help, ls, cat /hello.txt, uname\n",
    ),
    ("/etc/motd", "Welcome to RustOS.\n"),
    ("/etc/hostname", "rustos\n"),
];

/// Build the 1 MiB rustfs ramdisk image for the disk image: a fresh
/// `Filesystem` seeded with [`RAMDISK_SEED_FILES`]. The image is
/// written next to `disk.img` as `ramdisk.img` (kept and
/// inspectable) and passed to the bootloader CLI as `--ramdisk`, so
/// the UEFI stage loads it and the kernel installs it as its
/// read-only root fs. A build error here is loud — an image without
/// its ramdisk would boot a shell whose `ls` / `cat` answer
/// `-ENOENT` with no visible cause.
pub fn build_ramdisk_image() -> Result<Vec<u8>, String> {
    let mut fs = rustos_fs::Filesystem::create_mb(1)
        .map_err(|e| format!("ramdisk: cannot create 1 MiB rustfs image: {e:?}"))?;
    for (path, contents) in RAMDISK_SEED_FILES {
        fs.write_file(path, contents.as_bytes()).map_err(|e| {
            format!("ramdisk: cannot seed {path}: {e:?}")
        })?;
    }
    Ok(fs.into_image())
}

/// The disk-partition seed files (Batch 15): the four ramdisk
/// files, plus a marker that proves a file lives on the disk
/// partition — writable, and still there after a reboot — rather
/// than on the read-only ramdisk.
pub const DISK_SEED_FILES: &[(&str, &str)] = &[
    ("/hello.txt", "Hello from RustOS!\n"),
    (
        "/README.txt",
        "RustOS 0.1.0\nA tiny operating system written in Rust.\nTry: help, ls, cat /hello.txt, uname\n",
    ),
    ("/etc/motd", "Welcome to RustOS.\n"),
    ("/etc/hostname", "rustos\n"),
    (
        "/disk.txt",
        "This file lives on the disk partition.\nWrites here persist across reboots.\n",
    ),
];

/// Size of the disk RUSTFS partition, in MiB (Batch 15): 8 MiB
/// (2048 blocks, 64 inodes) — room for the five seed files plus
/// a working set of user files, small enough to cache whole in
/// the kernel heap (see `rustos-kernel/src/fs.rs`).
pub const DISKFS_SIZE_MB: usize = 8;

/// Build the rustfs disk-partition image: a fresh `Filesystem`
/// seeded with [`DISK_SEED_FILES`]. The image is written next
/// to `disk.img` as `rustfs.img` (kept and inspectable) and
/// appended to the disk as its second GPT partition by
/// `rustos-image append-rustfs`, so the kernel mounts it at boot
/// as its writable root fs. A build error here is loud, like the
/// ramdisk's: an image without its disk partition would boot
/// with the ramdisk as root and `write` answering `-EBADF` with
/// no visible cause.
pub fn build_diskfs_image() -> Result<Vec<u8>, String> {
    let mut fs = rustos_fs::Filesystem::create_mb(DISKFS_SIZE_MB)
        .map_err(|e| format!("diskfs: cannot create {DISKFS_SIZE_MB} MiB rustfs image: {e:?}"))?;
    for (path, contents) in DISK_SEED_FILES {
        fs.write_file(path, contents.as_bytes())
            .map_err(|e| format!("diskfs: cannot seed {path}: {e:?}"))?;
    }
    Ok(fs.into_image())
}

/// Run a command in `dir`, capturing stdout+stderr.
/// Returns (success, combined output tail, up to ~2000 chars).
///
/// `RUSTUP_TOOLCHAIN` is stripped from the child environment: when this
/// orchestrator itself runs under `cargo run`, rustup sets that variable
/// to the *parent* toolchain (stable), and a child `cargo` would inherit
/// it instead of honouring the repo's own `rust-toolchain.toml`.
/// That broke the nightly repos (`rustos-bootloader`, `rustos-kernel` —
/// nightly is required for `-Zbuild-std` / `extern "x86-interrupt"`).
/// Stripping it lets rustup pick each repo's pinned toolchain.
pub fn run_command(dir: &Path, program: &str, args: &[&str]) -> Result<(bool, String), String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .map_err(|e| format!("failed to spawn '{}': {}", program, e))?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !stderr.is_empty() {
        combined.push_str(&stderr);
    }
    // Keep only the tail so a huge cargo log does not flood the summary.
    let tail: String = combined.chars().rev().take(2000).collect::<String>().chars().rev().collect();
    Ok((output.status.success(), tail))
}

/// Test args per repo. The kernel defaults to the bare-metal target
/// (`x86_64-unknown-none` in its `.cargo/config.toml`), which has no `std`
/// or test harness, so its host unit tests must name the host target
/// explicitly: `cargo test --target x86_64-unknown-linux-gnu`.
/// `rustos-hello`, `rustos-sh`, `rustos-init`,
/// `rustos-compositor`, and `rustos-terminal` have the same shape (a
/// `.cargo/config.toml` pinning `x86_64-unknown-none` for the program
/// binary, while their lib tests need `std`), so they get the same
/// special case. Every other repo tests with plain `cargo test`.
pub fn test_args_for(name: &str) -> Vec<&'static str> {
    match name {
        "rustos-kernel" | "rustos-hello" | "rustos-sh" | "rustos-init" | "rustos-compositor"
        | "rustos-terminal" => {
            vec!["test", "--quiet", "--target", "x86_64-unknown-linux-gnu"]
        }
        _ => vec!["test", "--quiet"],
    }
}

/// Repos whose libraries cross-check for `riscv64gc-unknown-none-elf`
/// (Phase 0 of the RISC-V port), in dependency order. This is the
/// proof that the "shared" code really is shared: every crate here
/// compiles for the bare-metal riscv target with no x86 assumptions.
///
/// Deliberately NOT in this list, with the reason:
/// * `rustos-shell` — the lib is std-only by design (the on-box
///   shell is `rustos-sh`, which IS here); only its `parser` module
///   is core-only. A no_std shell lib is a later phase's job.
/// * `rustos-netapps` — std-only, host-tested only; not in the
///   booting system and not a kernel dep.
/// * `rustos-image`, `rustos-bootloader`, `rustos-runner`,
///   `rustos-installer`, `rustos-toolchain`, `rustos-build` — host
///   tools. They run on the development workstation (std), never on the target.
/// * `rustos-fs`'s `rustos-mkfs` *binary* is host-only too — the
///   check below is `--lib` (with the `no_std` feature, the mode the
///   kernel already uses) for that reason.
pub const RISCV_CHECK_REPOS: &[&str] = &[
    "rustos-hal",
    "rustos-syscall",
    "rustos-ipc",
    "rustos-fs",
    "rustos-memory",
    "rustos-scheduler",
    "rustos-process",
    "rustos-libc",
    "rustos-coreutils",
    "rustos-interrupts",
    "rustos-storage",
    "rustos-nic",
    "rustos-drivers",
    "rustos-fb",
    "rustos-tty",
    "rustos-users",
    "rustos-net",
    "rustos-power",
    "rustos-nvme",
    "rustos-usb",
    "rustos-hello",
    "rustos-sh",
    "rustos-init",
    "rustos-compositor",
    "rustos-gui",
    "rustos-terminal",
    "rustos-kernel",
];

/// Check args for a riscv64 cross-check of one repo: `cargo check
/// --target riscv64gc-unknown-none-elf --lib`. `rustos-fs` needs its
/// `no_std` feature (the mode the kernel already uses — the default
/// feature set is std, and the bare-metal target has no `std`).
/// The kernel is the exception: its binary is riscv64-buildable
/// since Phase 1 (OpenSBI `_start`, SBI console, DTB parse), so
/// its check covers lib + bin — the bin is where `_start` and the
/// panic handler live, and a lib-only check would miss them. Every
/// other repo's binary is host-only (or x86_64-only, for the
/// userspace programs), so they stay `--lib`.
pub fn riscv_check_args_for(name: &str) -> Vec<&'static str> {
    match name {
        "rustos-fs" => vec![
            "check",
            "--target",
            "riscv64gc-unknown-none-elf",
            "--features",
            "no_std",
            "--lib",
        ],
        "rustos-kernel" => vec!["check", "--target", "riscv64gc-unknown-none-elf"],
        _ => vec!["check", "--target", "riscv64gc-unknown-none-elf", "--lib"],
    }
}

/// Run `cargo check --target riscv64gc-unknown-none-elf` for one
/// repo's library (see [`riscv_check_args_for`]). Missing repos are
/// SKIPPED. The result is named `<repo> (riscv64)` so the summary
/// distinguishes it from the host test of the same repo.
pub fn cargo_check_riscv(repo: &RepoInfo) -> RepoResult {
    let name = format!("{} (riscv64)", repo.name);
    if !repo.present {
        return RepoResult::skipped(&name, &repo.path);
    }
    match run_command(&repo.path, "cargo", &riscv_check_args_for(&repo.name)) {
        Ok((true, _)) => RepoResult::pass(
            &name,
            "cargo check --target riscv64gc-unknown-none-elf passed",
        ),
        Ok((false, out)) => RepoResult::fail(
            &name,
            &format!("riscv64 check failed: {}", last_line(&out)),
        ),
        Err(e) => RepoResult::fail(&name, &e),
    }
}

/// Run `cargo test` in a repo. Missing repos are SKIPPED.
pub fn cargo_test(repo: &RepoInfo) -> RepoResult {
    if !repo.present {
        return RepoResult::skipped(&repo.name, &repo.path);
    }
    match run_command(&repo.path, "cargo", &test_args_for(&repo.name)) {
        Ok((true, _)) => RepoResult::pass(&repo.name, "cargo test passed"),
        Ok((false, out)) => RepoResult::fail(
            &repo.name,
            &format!("cargo test failed: {}", last_line(&out)),
        ),
        Err(e) => RepoResult::fail(&repo.name, &e),
    }
}

/// The riscv64 kernel's entry address (Phase 1 of the RISC-V
/// port): OpenSBI jumps to `_start` at 0x80200000 — NOT 0x80000000
/// (OpenSBI itself occupies the bottom of RAM; a script that still
/// says 0x80000000 collides with it and nothing boots).
pub const RISCV_KERNEL_ENTRY: usize = 0x80200000;

/// Detail line for a built riscv64 kernel ELF: path, size, entry,
/// and the QEMU command that boots it. Pure function —
/// unit-tested.
///
/// The boot line (Phase 6): the disk drive first (so the blk
/// device keeps DTB slot 0), then the GPU device (slot 1), with
/// `-display gtk` for the GPU window and `-serial stdio` keeping
/// the serial log on stdout — `-nographic` would kill the
/// display, so it is gone. Phase 7 adds the net device (slot 2):
/// user-mode networking, guest 10.0.2.15, gateway 10.0.2.2 —
/// only the gateway answers ICMP under it. Desktop Phase 1 adds
/// the keyboard device (slot 3) and the mouse device (slot 4),
/// in that order, after the net device: the kernel probes every
/// virtio-mmio slot, so the order is not load-bearing, but it is
/// stable — blk, gpu, net, keyboard, mouse. Run it from the
/// rust-os/ dir (the disk image path is relative to it).
pub fn riscv_kernel_elf_detail(elf: &Path, size: u64) -> String {
    format!(
        "riscv64 kernel ELF {} ({} bytes, entry 0x{:x}) — boot: qemu-system-riscv64 -machine virt -m 512M -display gtk -serial stdio -bios default -kernel {} -drive file=disk-riscv.img,format=raw,if=none,id=hd0 -device virtio-blk-device,drive=hd0 -device virtio-gpu-device -netdev user,id=net0 -device virtio-net-device,netdev=net0,mac=52:54:00:12:34:56 -device virtio-keyboard-device -device virtio-mouse-device",
        elf.display(),
        size,
        RISCV_KERNEL_ENTRY,
        elf.display()
    )
}

/// Build the riscv64 kernel ELF (Phase 1 of the RISC-V port):
/// `cargo build --target riscv64gc-unknown-none-elf` in
/// rustos-kernel. The ELF lands at
/// `target/riscv64gc-unknown-none-elf/debug/rustos-kernel` with
/// entry [`RISCV_KERNEL_ENTRY`] — boot it directly with QEMU (see
/// [`riscv_kernel_elf_detail`]); the riscv64 disk image
/// (`disk-riscv.img`, Phase 5) is a separate step in the CLI.
/// Missing repo: SKIPPED. Build failure: FAIL with the last log
/// line. A build that succeeds but leaves no ELF behind is FAIL
/// too — a missing file here would mean the next step silently
/// boots nothing. An ELF whose entry is not
/// [`RISCV_KERNEL_ENTRY`] is FAIL too (cargo does not track
/// `linker.ld` — see [`read_elf64_entry`]).
pub fn cargo_build_riscv_kernel(repo: &RepoInfo) -> RepoResult {
    let name = "rustos-kernel (riscv64 elf)";
    if !repo.present {
        return RepoResult::skipped(name, &repo.path);
    }
    match run_command(
        &repo.path,
        "cargo",
        &["build", "--target", "riscv64gc-unknown-none-elf"],
    ) {
        Ok((true, _)) => {
            let elf = repo
                .path
                .join("target")
                .join("riscv64gc-unknown-none-elf")
                .join("debug")
                .join("rustos-kernel");
            match std::fs::metadata(&elf) {
                Ok(m) => match read_elf64_entry(&elf) {
                    Some(actual) if actual as usize == RISCV_KERNEL_ENTRY => {
                        RepoResult::pass(name, &riscv_kernel_elf_detail(&elf, m.len()))
                    }
                    Some(actual) => RepoResult::fail(
                        name,
                        &format!(
                            "ELF entry mismatch: {} has entry 0x{:x}, want 0x{:x} — cargo does not track linker.ld; touch the bin source (src/riscv_entry.rs) and rebuild",
                            elf.display(),
                            actual,
                            RISCV_KERNEL_ENTRY
                        ),
                    ),
                    None => RepoResult::fail(
                        name,
                        &format!("built, but {} is not a readable ELF64 file", elf.display()),
                    ),
                },
                Err(e) => RepoResult::fail(
                    name,
                    &format!("built, but ELF not found at {}: {}", elf.display(), e),
                ),
            }
        }
        Ok((false, out)) => RepoResult::fail(
            name,
            &format!("riscv64 kernel build failed: {}", last_line(&out)),
        ),
        Err(e) => RepoResult::fail(name, &e),
    }
}

/// Build one userspace program for riscv64 (Phase 3 of the
/// RISC-V port): `cargo build --target
/// riscv64gc-unknown-none-elf` in the program's repo. The ELF
/// lands at `target/riscv64gc-unknown-none-elf/debug/<bin>` with
/// the given entry (the program's slot base, e.g. hello
/// 0x83000000) — the kernel embeds it via `include_bytes!` (see
/// [`riscv_program_elf_detail`]). Missing repo: SKIPPED. Build
/// failure: FAIL with the last log line. A build that succeeds
/// but leaves no ELF behind is FAIL too.
pub fn cargo_build_riscv_program(repo: &RepoInfo, bin: &str, entry: usize) -> RepoResult {
    let name = format!("{} (riscv64 elf)", repo.name);
    if !repo.present {
        return RepoResult::skipped(&name, &repo.path);
    }
    match run_command(
        &repo.path,
        "cargo",
        &["build", "--target", "riscv64gc-unknown-none-elf"],
    ) {
        Ok((true, _)) => {
            let elf = repo
                .path
                .join("target")
                .join("riscv64gc-unknown-none-elf")
                .join("debug")
                .join(bin);
            match std::fs::metadata(&elf) {
                Ok(m) => match read_elf64_entry(&elf) {
                    Some(actual) if actual as usize == entry => {
                        RepoResult::pass(&name, &riscv_program_elf_detail(&elf, m.len(), entry))
                    }
                    Some(actual) => RepoResult::fail(
                        &name,
                        &format!(
                            "ELF entry mismatch: {} has entry 0x{:x}, want 0x{:x} — cargo does not track linker.ld; touch the bin source (src/bin/{}.rs) and rebuild",
                            elf.display(),
                            actual,
                            entry,
                            bin
                        ),
                    ),
                    None => RepoResult::fail(
                        &name,
                        &format!("built, but {} is not a readable ELF64 file", elf.display()),
                    ),
                },
                Err(e) => RepoResult::fail(
                    &name,
                    &format!("built, but ELF not found at {}: {}", elf.display(), e),
                ),
            }
        }
        Ok((false, out)) => RepoResult::fail(
            &name,
            &format!("riscv64 {} build failed: {}", bin, last_line(&out)),
        ),
        Err(e) => RepoResult::fail(&name, &e),
    }
}

/// Read an ELF64 little-endian file's entry point (e_entry at
/// offset 24) — the read-back the build steps use so a stale ELF
/// (cargo does not track `linker.ld`) cannot pass as the entry it
/// was asked for. Returns `None` when the file is not a readable
/// ELF64 LE header.
pub fn read_elf64_entry(elf: &Path) -> Option<u64> {
    let bytes = std::fs::read(elf).ok()?;
    // ELF64 header: 16-byte ident, then e_type (2), e_machine
    // (2), e_version (4), e_entry (8, offset 24), all LE.
    if bytes.len() < 32 || &bytes[0..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
        return None;
    }
    Some(u64::from_le_bytes(bytes[24..32].try_into().ok()?))
}

/// Detail line for a riscv64 userspace-program ELF: path, size,
/// and entry — the three facts the kernel build consumes (the
/// entry must be the program's slot base, or the kernel's loader
/// maps it at the wrong address). The entry is read back from the
/// ELF header itself ([`read_elf64_entry`]), not taken from the
/// caller's `entry`: cargo does not track `linker.ld`, so a script
/// change that never relinked would otherwise report the requested
/// entry over a stale ELF. No QEMU hint here: programs do not boot
/// alone — the kernel ELF (see [`riscv_kernel_elf_detail`]) loads
/// them.
pub fn riscv_program_elf_detail(elf: &Path, size: u64, entry: usize) -> String {
    format!(
        "riscv64 {} ELF {} ({} bytes, entry 0x{:x}) — embedded by the riscv64 kernel build",
        elf.file_name().unwrap_or_default().to_string_lossy(),
        elf.display(),
        size,
        entry
    )
}

/// Run `cargo build` in a repo. Missing repos are SKIPPED.
pub fn cargo_build(repo: &RepoInfo) -> RepoResult {
    if !repo.present {
        return RepoResult::skipped(&repo.name, &repo.path);
    }
    match run_command(&repo.path, "cargo", &["build"]) {
        Ok((true, _)) => RepoResult::pass(&repo.name, "cargo build passed"),
        Ok((false, out)) => RepoResult::fail(
            &repo.name,
            &format!("cargo build failed: {}", last_line(&out)),
        ),
        Err(e) => RepoResult::fail(&repo.name, &e),
    }
}

/// Run `cargo clean` in a repo. Missing repos are SKIPPED.
pub fn cargo_clean(repo: &RepoInfo) -> RepoResult {
    if !repo.present {
        return RepoResult::skipped(&repo.name, &repo.path);
    }
    match run_command(&repo.path, "cargo", &["clean"]) {
        Ok((true, _)) => RepoResult::pass(&repo.name, "cargo clean done"),
        Ok((false, out)) => RepoResult::fail(
            &repo.name,
            &format!("cargo clean failed: {}", last_line(&out)),
        ),
        Err(e) => RepoResult::fail(&repo.name, &e),
    }
}

/// Check `nm` output for the allocator-wiring invariant of a
/// userspace program binary: exactly one `RustosAlloc` static —
///
/// rustos-libc's `ALLOCATOR` — and no program-local `ALLOC`.
///
/// Why this exists (Batch 9 live boot, 2026-11-22): both user
/// programs exited 1 before printing anything. `start()` had
/// installed the heap into libc's `ALLOCATOR`, but each program
/// declared its own `#[global_allocator] static ALLOC` — a second,
/// never-initialised `RustosAlloc` — and `format!` allocates
/// through the global allocator, so the first print failed every
/// allocation, panicked, and exited 1. The fix is one allocator:
/// libc's `ALLOCATOR` carries `#[global_allocator]` on freestanding
/// targets and programs declare none. Host unit tests cannot see
/// that wiring (they build for the host target, where the
/// attribute is off), so this check reads the shipped binary's
/// symbol table instead: a program-local `ALLOC` static in the
/// freestanding ELF means the bug is back.
///
/// `nm` prints one symbol per line: `<address> <type> <name>`.
/// Only data/bss statics (types `b`/`B`/`d`/`D`/`r`/`R`) can be
/// allocator instances; function symbols (`t`/`T`, e.g.
/// `RustosAlloc::init`, `GlobalAlloc::alloc`) are ignored. The
/// check is pure over the output, so unit tests can drive it with
/// sample `nm` text.
pub fn check_allocator_symbols(nm_output: &str) -> Result<(), String> {
    let mut allocator = 0usize;
    let mut local_alloc = Vec::new();
    let mut other_alloc_statics = Vec::new();
    for line in nm_output.lines() {
        let mut parts = line.split_whitespace();
        let (_addr, ty, name) = match (parts.next(), parts.next(), parts.next()) {
            (Some(a), Some(t), Some(n)) => (a, t, n),
            _ => continue,
        };
        if !matches!(ty, "b" | "B" | "d" | "D" | "r" | "R") {
            continue;
        }
        if !name.contains("ALLOC") {
            continue;
        }
        if name.contains("9ALLOCATOR") {
            allocator += 1;
        } else if name.ends_with("5ALLOC") {
            local_alloc.push(name.to_string());
        } else {
            other_alloc_statics.push(name.to_string());
        }
    }
    if allocator != 1 {
        return Err(format!(
            "expected exactly one rustos-libc ALLOCATOR static, found {}",
            allocator
        ));
    }
    if !local_alloc.is_empty() {
        return Err(format!(
            "program-local #[global_allocator] ALLOC static(s) present ({}): \
             start() initialises libc's ALLOCATOR, but format!/Vec/String \
             allocate through the program's own never-initialised ALLOC — \
             the Batch 9 exit(1) bug",
            local_alloc.join(", ")
        ));
    }
    if !other_alloc_statics.is_empty() {
        return Err(format!(
            "unexpected RustosAlloc static(s): {}",
            other_alloc_statics.join(", ")
        ));
    }
    Ok(())
}

/// Verify a userspace program binary's allocator wiring with `nm`:
/// the freestanding ELF at
/// `<repo>/target/x86_64-unknown-none/debug/<bin>` must contain
/// exactly one `RustosAlloc` static (libc's `ALLOCATOR`) — see
/// [`check_allocator_symbols`]. Missing repo/binary: SKIPPED.
/// `nm` not on PATH, or the check failing: FAIL.
pub fn verify_program_allocator(repo: &RepoInfo, bin: &str) -> RepoResult {
    verify_program_allocator_for_target(repo, bin, "x86_64-unknown-none")
}

/// Verify a userspace program binary's allocator wiring for one
/// target triple: the freestanding ELF at
/// `<repo>/target/<target>/debug/<bin>` must contain exactly one
/// `RustosAlloc` static — see [`check_allocator_symbols`].
///
/// The `nm` differs by target: host GNU `nm` cannot parse a
/// riscv64 ELF, so the riscv64 check reads `llvm-nm` out of the
/// toolchain's sysroot (`rustc --print sysroot` +
/// `/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-nm` — `rustup
/// which llvm-nm` does not resolve, verified 2026-12-01, so do not
/// use it). `llvm-nm` prints the same `<address> <type> <name>`
/// lines, so [`check_allocator_symbols`] parses both unchanged.
/// Missing repo/binary, or `llvm-nm` not found: SKIPPED for the
/// binary, FAIL for the tool.
pub fn verify_program_allocator_for_target(repo: &RepoInfo, bin: &str, target: &str) -> RepoResult {
    // Step names stay short and stable: the x86 check keeps its
    // old name (`rustos-hello-allocator`); the riscv one gains a
    // suffix, so the two show as separate steps in one gate run.
    let name = if target.starts_with("riscv") {
        format!("{}-allocator-riscv64", repo.name)
    } else {
        format!("{}-allocator", repo.name)
    };
    if !repo.present {
        return RepoResult::skipped(&name, &repo.path);
    }
    let binary = repo
        .path
        .join("target")
        .join(target)
        .join("debug")
        .join(bin);
    if !binary.is_file() {
        return RepoResult::skipped(&name, &binary);
    }
    let (nm, nm_desc) = if target == "riscv64gc-unknown-none-elf" {
        match find_llvm_nm() {
            Some(p) => (p, "llvm-nm (toolchain sysroot)"),
            None => {
                return RepoResult::fail(
                    &name,
                    "llvm-nm not found in the toolchain sysroot \
                     (rustc --print sysroot/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-nm)",
                );
            }
        }
    } else {
        match find_on_path("nm") {
            Some(p) => (p, "nm"),
            None => {
                return RepoResult::fail(
                    &name,
                    "nm not found on PATH (binutils is required to verify the allocator wiring)",
                );
            }
        }
    };
    let output = std::process::Command::new(&nm)
        .arg(&binary)
        .env_remove("RUSTUP_TOOLCHAIN")
        .output();
    let output = match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            return RepoResult::fail(
                &name,
                &format!(
                    "{} failed on {}: {}",
                    nm_desc,
                    binary.display(),
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            );
        }
        Err(e) => return RepoResult::fail(&name, &format!("failed to spawn {}: {}", nm_desc, e)),
    };
    match check_allocator_symbols(&output) {
        Ok(()) => RepoResult::pass(
            &name,
            "one RustosAlloc static (libc ALLOCATOR), no program-local ALLOC",
        ),
        Err(e) => RepoResult::fail(&name, &e),
    }
}

/// Locate `llvm-nm` in the active toolchain's sysroot: `rustc
/// --print sysroot` + `/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-nm`.
/// Returns `None` when `rustc` fails or the file is not there.
pub fn find_llvm_nm() -> Option<String> {
    let output = std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sysroot = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let cand = PathBuf::from(sysroot)
        .join("lib")
        .join("rustlib")
        .join("x86_64-unknown-linux-gnu")
        .join("bin")
        .join("llvm-nm");
    if cand.is_file() {
        Some(cand.to_string_lossy().into_owned())
    } else {
        None
    }
}

fn last_line(out: &str) -> String {
    out.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("unknown error")
        .trim()
        .to_string()
}

/// Find a program on PATH (hand-rolled, std-only).
pub fn find_on_path(program: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(program);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    fn tmp_root() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("rustos-build-test-{}-{}", std::process::id(), n));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn discovery_finds_present_and_missing_in_order() {
        let root = tmp_root();
        // Two present repos, one directory without Cargo.toml, rest absent.
        fs::create_dir_all(root.join("rustos-image")).unwrap();
        fs::write(root.join("rustos-image/Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::create_dir_all(root.join("rustos-shell")).unwrap();
        fs::write(root.join("rustos-shell/Cargo.toml"), "[package]\nname=\"y\"\n").unwrap();
        fs::create_dir_all(root.join("rustos-kernel")).unwrap(); // no Cargo.toml -> missing
        let repos = discover_repos(&root);
        assert_eq!(repos.len(), REPO_ORDER.len());
        assert_eq!(
            repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            REPO_ORDER
        );
        let by_name = |n: &str| repos.iter().find(|r| r.name == n).unwrap();
        assert!(by_name("rustos-image").present);
        assert!(by_name("rustos-shell").present);
        assert!(!by_name("rustos-kernel").present);
        assert!(!by_name("rustos-toolchain").present);
        assert_eq!(by_name("rustos-toolchain").path, root.join("rustos-toolchain"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn summary_formatting() {
        let results = vec![
            RepoResult::pass("rustos-image", "cargo test passed"),
            RepoResult::fail("rustos-kernel", "cargo test failed: boom"),
            RepoResult::skipped("rustos-fs", Path::new("/x/rustos-fs")),
        ];
        let s = format_summary(&results);
        assert!(s.contains("repo"));
        assert!(s.contains("rustos-image"));
        assert!(s.contains("PASS"));
        assert!(s.contains("FAIL"));
        assert!(s.contains("SKIPPED"));
        assert!(s.contains("missing: /x/rustos-fs"));
        assert!(s.contains("total: 3  passed: 1  failed: 1  skipped: 1"));
        assert!(any_failed(&results));
        assert!(!any_failed(&results[..1]));
    }

    #[test]
    fn summary_empty_and_all_skipped() {
        let s = format_summary(&[]);
        assert!(s.contains("total: 0"));
        let all_skip: Vec<RepoResult> = REPO_ORDER
            .iter()
            .map(|n| RepoResult::skipped(n, Path::new("/none")))
            .collect();
        assert!(!any_failed(&all_skip));
        // Derived, not hardcoded: Batch 9 added rustos-sh as the
        // 24th repo and the old literal "23" went stale (the suite
        // then failed on a count, not on behaviour).
        assert!(format_summary(&all_skip).contains(&format!("skipped: {}", REPO_ORDER.len())));
    }

    #[test]
    fn kernel_and_hello_tests_use_host_target() {
        assert_eq!(
            test_args_for("rustos-kernel"),
            vec!["test", "--quiet", "--target", "x86_64-unknown-linux-gnu"]
        );
        // rustos-hello pins the bare-metal target for its binary,
        // so its lib tests need the host target too (plain
        // `cargo test` there fails: no `std` on
        // x86_64-unknown-none).
        assert_eq!(
            test_args_for("rustos-hello"),
            vec!["test", "--quiet", "--target", "x86_64-unknown-linux-gnu"]
        );
        assert_eq!(test_args_for("rustos-fs"), vec!["test", "--quiet"]);
        assert_eq!(test_args_for("rustos-bootloader"), vec!["test", "--quiet"]);
    }

    #[test]
    fn run_command_strips_rustup_toolchain() {
        // A parent `cargo run` sets RUSTUP_TOOLCHAIN=stable; child cargo
        // invocations must NOT inherit it, or nightly repos break.
        std::env::set_var("RUSTUP_TOOLCHAIN", "stable-x86_64-unknown-linux-gnu");
        let dir = tmp_root();
        let (ok, out) = run_command(&dir, "sh", &["-c", "echo \"tc=[$RUSTUP_TOOLCHAIN]\""]).unwrap();
        assert!(ok);
        assert!(out.contains("tc=[]"), "child saw RUSTUP_TOOLCHAIN: {out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_true_and_false() {
        let dir = tmp_root();
        let (ok, _) = run_command(&dir, "true", &[]).unwrap();
        assert!(ok);
        let (ok, _) = run_command(&dir, "false", &[]).unwrap();
        assert!(!ok);
        assert!(run_command(&dir, "definitely-not-a-real-program-xyz", &[]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_test_skips_missing_repo() {
        let repo = RepoInfo {
            name: "rustos-fs".to_string(),
            path: PathBuf::from("/nonexistent/rustos-fs"),
            present: false,
        };
        let r = cargo_test(&repo);
        assert_eq!(r.status, StepStatus::Skipped);
        assert!(r.detail.contains("missing"));
        assert_eq!(cargo_build(&repo).status, StepStatus::Skipped);
        assert_eq!(cargo_clean(&repo).status, StepStatus::Skipped);
    }

    /// Sample `nm` output for a FIXED userspace program binary:
    /// exactly one `RustosAlloc` static (libc's ALLOCATOR). The
    /// function symbols that mention `RustosAlloc`/`GlobalAlloc`
    /// must be ignored — only data/bss statics count.
    const NM_FIXED: &str = "\
0000000000400150 t _RNvCs5fGHjzWXRav_7___rustc12___rust_alloc
0000000000401e70 T _RNvMs0_NtCs7h9ePDcZgSm_11rustos_libc4heapNtB5_11RustosAlloc4init
0000000000402090 T _RNvXs2_NtCs7h9ePDcZgSm_11rustos_libc4heapNtB5_11RustosAllocNtNtNtCsbQJWu2zlgTK_4core5alloc6global11GlobalAlloc5alloc
0000000000407ec8 B _RNvNtCs7h9ePDcZgSm_11rustos_libc4heap9ALLOCATOR
0000000000400000 T _start
";

    /// The same, but as the Batch 9 live boot shipped it: the
    /// program's own never-initialised `ALLOC` beside libc's
    /// `ALLOCATOR` — `format!` allocated through the dead one and
    /// both programs exited 1 before printing anything.
    const NM_BROKEN: &str = "\
0000000000400150 t _RNvCs5fGHjzWXRav_7___rustc12___rust_alloc
0000000000401e70 T _RNvMs0_NtCs7h9ePDcZgSm_11rustos_libc4heapNtB5_11RustosAlloc4init
0000000000407ea0 b _RNvCskjHm0zGAuJv_5hello5ALLOC
0000000000407ec8 B _RNvNtCs7h9ePDcZgSm_11rustos_libc4heap9ALLOCATOR
0000000000400000 T _start
";

    #[test]
    fn allocator_wiring_accepts_the_single_allocator_binary() {
        assert_eq!(check_allocator_symbols(NM_FIXED), Ok(()));
    }

    #[test]
    fn allocator_wiring_rejects_a_program_local_alloc() {
        let err = check_allocator_symbols(NM_BROKEN).unwrap_err();
        assert!(err.contains("program-local"), "{err}");
        assert!(err.contains("5hello5ALLOC"), "{err}");
    }

    #[test]
    fn allocator_wiring_rejects_a_missing_allocator() {
        let none = "0000000000400000 T _start\n";
        let err = check_allocator_symbols(none).unwrap_err();
        assert!(err.contains("exactly one"), "{err}");
        // Two ALLOCATOR statics is just as wrong as none: there
        // must be exactly one instance for start() to initialise.
        let two = format!("{NM_FIXED}0000000000407f00 B _RNvNtCs7h9ePDcZgSm_11rustos_libc4heap9ALLOCATOR\n");
        let err = check_allocator_symbols(&two).unwrap_err();
        assert!(err.contains("exactly one"), "{err}");
    }

    #[test]
    fn ramdisk_image_seeds_the_four_files() {
        // Batch 14: the image `do_image` writes as ramdisk.img is
        // exactly 1 MiB and carries the four seed files with the
        // demo's contents — read back through the real reader, not
        // the builder's own bookkeeping.
        let image = build_ramdisk_image().unwrap();
        assert_eq!(image.len(), 1024 * 1024);
        let mut out = [0u8; 128];
        let n = rustos_fs::reader::read_file_into(&image, "/hello.txt", &mut out).unwrap();
        assert_eq!(&out[..n], b"Hello from RustOS!\n");
        let n = rustos_fs::reader::read_file_into(&image, "/README.txt", &mut out).unwrap();
        assert_eq!(
            &out[..n],
            b"RustOS 0.1.0\nA tiny operating system written in Rust.\nTry: help, ls, cat /hello.txt, uname\n"
        );
        let n = rustos_fs::reader::read_file_into(&image, "/etc/motd", &mut out).unwrap();
        assert_eq!(&out[..n], b"Welcome to RustOS.\n");
        let n = rustos_fs::reader::read_file_into(&image, "/etc/hostname", &mut out).unwrap();
        assert_eq!(&out[..n], b"rustos\n");
        // And the root lists exactly the three top-level entries.
        let mut entries = [rustos_fs::reader::DirEntry {
            inode: 0,
            file_type: 0,
            name: [0; rustos_fs::reader::MAX_NAME_LEN],
            name_len: 0,
        }; 64];
        let n = rustos_fs::reader::list_dir_into(&image, "/", &mut entries).unwrap();
        let names: Vec<&str> = entries[..n].iter().map(|e| e.name_str()).collect();
        assert_eq!(names, vec!["hello.txt", "README.txt", "etc"]);
        // The seed list itself is the four files, no more.
        assert_eq!(RAMDISK_SEED_FILES.len(), 4);
    }

    #[test]
    fn diskfs_image_seeds_the_five_files() {
        // Batch 15: the image `do_image` writes as rustfs.img is
        // exactly 8 MiB and carries the five seed files — the four
        // ramdisk files plus the disk marker, which is how a boot
        // proves it is looking at the disk fs, not the ramdisk.
        let image = build_diskfs_image().unwrap();
        assert_eq!(image.len(), DISKFS_SIZE_MB * 1024 * 1024);
        let fs = rustos_fs::Filesystem::open(image.clone()).unwrap();
        for (path, contents) in DISK_SEED_FILES {
            assert_eq!(fs.read_file(path).unwrap(), contents.as_bytes(), "{path}");
        }
        let mut entries = [rustos_fs::reader::DirEntry {
            inode: 0,
            file_type: 0,
            name: [0; rustos_fs::reader::MAX_NAME_LEN],
            name_len: 0,
        }; 64];
        let n = rustos_fs::reader::list_dir_into(&image, "/", &mut entries).unwrap();
        let names: Vec<&str> = entries[..n].iter().map(|e| e.name_str()).collect();
        assert_eq!(names, vec!["hello.txt", "README.txt", "etc", "disk.txt"]);
        assert_eq!(DISK_SEED_FILES.len(), 5);
        // The disk marker is absent from the ramdisk.
        let ramdisk = build_ramdisk_image().unwrap();
        let mut out = [0u8; 128];
        assert!(rustos_fs::reader::read_file_into(&ramdisk, "/disk.txt", &mut out).is_err());
    }

    #[test]
    fn riscv_check_set_is_in_repo_order_and_excludes_host_only() {
        // Every riscv check target is a repo the orchestrator knows,
        // and the host-only crates stay out (see RISCV_CHECK_REPOS).
        for name in RISCV_CHECK_REPOS {
            assert!(
                REPO_ORDER.contains(name),
                "{name} is in RISCV_CHECK_REPOS but not in REPO_ORDER"
            );
        }
        assert!(!RISCV_CHECK_REPOS.contains(&"rustos-shell"));
        assert!(!RISCV_CHECK_REPOS.contains(&"rustos-netapps"));
        assert!(!RISCV_CHECK_REPOS.contains(&"rustos-build"));
        assert!(!RISCV_CHECK_REPOS.contains(&"rustos-image"));
        // The minimum set from the Phase 0 plan is all present.
        for name in [
            "rustos-syscall",
            "rustos-ipc",
            "rustos-fs",
            "rustos-scheduler",
            "rustos-process",
            "rustos-libc",
            "rustos-coreutils",
            "rustos-kernel",
        ] {
            assert!(RISCV_CHECK_REPOS.contains(&name), "{name} missing");
        }
        // rustos-hal comes before the kernel that depends on it.
        let hal = REPO_ORDER.iter().position(|n| *n == "rustos-hal").unwrap();
        let kernel = REPO_ORDER.iter().position(|n| *n == "rustos-kernel").unwrap();
        assert!(hal < kernel);
    }

    #[test]
    fn riscv_check_args() {
        assert_eq!(
            riscv_check_args_for("rustos-syscall"),
            vec!["check", "--target", "riscv64gc-unknown-none-elf", "--lib"]
        );
        // rustos-fs needs its no_std feature on a bare-metal target.
        assert_eq!(
            riscv_check_args_for("rustos-fs"),
            vec![
                "check",
                "--target",
                "riscv64gc-unknown-none-elf",
                "--features",
                "no_std",
                "--lib"
            ]
        );
        // The kernel's binary is riscv64-buildable since Phase 1,
        // so its check covers lib + bin (no --lib): `_start` and
        // the panic handler live in the bin.
        assert_eq!(
            riscv_check_args_for("rustos-kernel"),
            vec!["check", "--target", "riscv64gc-unknown-none-elf"]
        );
    }

    #[test]
    fn riscv_kernel_elf_detail_names_path_size_and_entry() {
        let elf = Path::new("/root/rustos-kernel/target/riscv64gc-unknown-none-elf/debug/rustos-kernel");
        let d = riscv_kernel_elf_detail(elf, 1_347_984);
        assert!(d.contains("1347984"), "{d}");
        assert!(d.contains("entry 0x80200000"), "{d}");
        assert!(d.contains("qemu-system-riscv64"), "{d}");
        assert!(d.contains("-bios default"), "{d}");
        assert!(d.contains("-device virtio-blk-device,drive=hd0"), "{d}");
        assert!(d.contains("-device virtio-gpu-device"), "{d}");
        assert!(d.contains("-display gtk -serial stdio"), "{d}");
        assert!(!d.contains("-nographic"), "{d}");
        // Phase 7: user-mode networking for the virtio-net device.
        assert!(d.contains("-netdev user,id=net0"), "{d}");
        assert!(
            d.contains("-device virtio-net-device,netdev=net0,mac=52:54:00:12:34:56"),
            "{d}"
        );
        // Desktop Phase 1: the virtio keyboard and mouse, in
        // that order, after the net device (DTB slots 3 and 4 —
        // blk, gpu, net, keyboard, mouse).
        assert!(d.contains("-device virtio-keyboard-device"), "{d}");
        assert!(d.contains("-device virtio-mouse-device"), "{d}");
        assert!(
            d.find("-device virtio-net-device").unwrap()
                < d.find("-device virtio-keyboard-device").unwrap(),
            "{d}"
        );
        assert!(
            d.find("-device virtio-keyboard-device").unwrap()
                < d.find("-device virtio-mouse-device").unwrap(),
            "{d}"
        );
        assert!(d.contains(elf.to_str().unwrap()), "{d}");
        assert_eq!(RISCV_KERNEL_ENTRY, 0x80200000);
    }

    #[test]
    fn riscv_check_skips_a_missing_repo() {
        let repo = RepoInfo {
            name: "rustos-syscall".to_string(),
            path: PathBuf::from("/nonexistent/rustos-syscall"),
            present: false,
        };
        let r = cargo_check_riscv(&repo);
        assert_eq!(r.status, StepStatus::Skipped);
        assert_eq!(r.name, "rustos-syscall (riscv64)");
        assert!(r.detail.contains("missing"));
    }

    #[test]
    fn verify_allocator_skips_a_missing_binary() {
        let repo = RepoInfo {
            name: "rustos-hello".to_string(),
            path: PathBuf::from("/nonexistent/rustos-hello"),
            present: false,
        };
        assert_eq!(
            verify_program_allocator(&repo, "hello").status,
            StepStatus::Skipped
        );
        let repo = RepoInfo {
            name: "rustos-hello".to_string(),
            path: tmp_root(),
            present: true,
        };
        // Present repo, no freestanding binary built yet.
        assert_eq!(
            verify_program_allocator(&repo, "hello").status,
            StepStatus::Skipped
        );
        let _ = fs::remove_dir_all(&repo.path);
    }
}
