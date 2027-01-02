//! rustos-build CLI: test | build | image | run | clean

use rustos_build::{
    any_failed, cargo_build, cargo_build_riscv_kernel, cargo_build_riscv_program,
    cargo_check_riscv, cargo_clean, cargo_test, discover_repos, find_on_path, format_summary,
    run_command, verify_program_allocator, verify_program_allocator_for_target, RepoResult,
    StepStatus, REPO_ORDER, RISCV_CHECK_REPOS,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Return the orchestrator's help text.
/// Headless build tool for the whole tree, UI crates included.
fn usage() -> &'static str {
    "rustos-build — RustOS orchestrator\n\n\
     USAGE:\n  \
     rustos-build test [--root <dir>] [--arch <x86_64|riscv64|all>]\n  \
     rustos-build build [--root <dir>] [--size-mb 64] [--arch <x86_64|riscv64|all>]\n  \
     rustos-build image [--root <dir>] [--kernel <elf>] [--size-mb 64]\n  \
     rustos-build run [--root <dir>] [--image <disk.img>] [--timeout 10] \\\n      \
     [--ovmf] [--ovmf-code <path>] [--ovmf-vars <path>]\n  \
     rustos-build clean [--root <dir>]\n\n\
     Default --root is the parent of this repo (the rust-os/ dir).\n\n\
     `--arch` (test/build only; Phase 0 of the RISC-V port):\n  \
     `x86_64` runs the host test suites (test) / the x86_64 disk-image\n  \
     flow (build); `riscv64` runs only the riscv64 cross-checks\n  \
     (`cargo check --target riscv64gc-unknown-none-elf` for the\n  \
     shared crates + the kernel lib and bin), builds the riscv64\n  \
     userspace programs (hello + sh + init + compositor + terminal, Phases 3–4 and Desktop Phases 2–3), the riscv64\n  \
     kernel ELF (Phase 1: entry 0x80200000) and the riscv64 disk\n  \
     image (Phase 5: `disk-riscv.img`, a GPT disk with a single\n  \
     RUSTFS partition — no ESP, QEMU `virt` boots the kernel\n  \
     directly with `-kernel <elf>` plus `-drive\n  \
     file=disk-riscv.img,format=raw,if=none,id=hd0 -device\n  \
     virtio-blk-device,drive=hd0` and, since Phase 6,\n  \
     `-device virtio-gpu-device -display gtk -serial stdio`\n  \
     for the display — `-nographic` would kill it, so the\n  \
     serial stays on stdio instead — and, since Phase 7,\n  \
     `-netdev user,id=net0 -device virtio-net-device,netdev=net0,\\\n  \
     mac=52:54:00:12:34:56` for the network (user-mode networking:\n  \
     the guest is 10.0.2.15, the gateway 10.0.2.2 — only the\n  \
     gateway answers ICMP under it, so the boot self-test pings\n  \
     10.0.2.2 and the shell's `ping` defaults to it) and, since\n  \
     Desktop Phase 1, `-device virtio-keyboard-device -device\n  \
     virtio-mouse-device` for the keyboard and mouse (DTB slots 3\n  \
     and 4, after blk, gpu, net — the kernel probes every slot, so\n  \
     the order is not load-bearing, but it is stable); `all`\n  \
     runs both. `test` defaults to `all`; `build` defaults to\n  \
     `x86_64`.\n\n\
     `image`/`build` produce a BOOTABLE UEFI/GPT disk via\n  \
     rustos-bootloader: the ESP holds efi/boot/bootx64.efi, the kernel\n  \
     (kernel-x86_64) and boot.json. Without rustos-bootloader present\n  \
     they fall back to rustos-image, whose ESP holds only the kernel\n  \
     and is NOT UEFI-bootable. Boot the image with OVMF (see\n  \
     rustos-bootloader README for the exact QEMU command), or\n  \
     `rustos-build run --ovmf` to boot it under QEMU via rustos-run.\n"
}

/// Return the value following `name` in `args`, if present.
/// Headless argument helper.
fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == name)
        .map(|w| w[1].clone())
}

/// Resolve the tree root: the parent when run from `rustos-build/`
/// itself, else the current directory.
/// Headless.
fn default_root() -> PathBuf {
    // <root>/rustos-build/src/main.rs -> root is two levels up from CWD
    // when run from the repo; fall back to the parent of the current dir.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // If cwd is rustos-build itself, root is its parent.
    if cwd.file_name().map(|n| n == "rustos-build").unwrap_or(false) {
        cwd.parent().map(|p| p.to_path_buf()).unwrap_or(cwd)
    } else {
        cwd
    }
}

/// Find a discovered repository by name.
/// Headless lookup used by the build/test flows.
fn repo<'a>(repos: &'a [rustos_build::RepoInfo], name: &str) -> Option<&'a rustos_build::RepoInfo> {
    repos.iter().find(|r| r.name == name)
}

/// Build the riscv64 userspace programs (Phases 3–4 of the
/// RISC-V port) and verify their allocator wiring: hello
/// (0x83000000), sh (0x84000000), and init (0x85000000, Phase 4 —
/// its riscv binary is what the kernel loads at boot). The slots
/// moved up 32 MiB in Phase 5 (they were 0x81000000 /
/// 0x82000000 / 0x83000000): the kernel heap grew to 16 MiB for
/// the disk cache (see `rustos-kernel/src/arch/riscv64/layout.rs`).
/// The kernel's build.rs embeds all five ELFs, so they must be
/// built before the riscv64 kernel — the same order as the x86 flow
/// (hello/sh/init/compositor/terminal before the kernel).
fn build_riscv_programs(repos: &[rustos_build::RepoInfo], results: &mut Vec<RepoResult>) {
    for (name, bin, entry) in [
        ("rustos-hello", "hello", 0x8300_0000usize),
        ("rustos-sh", "sh", 0x8400_0000usize),
        ("rustos-init", "init", 0x8500_0000usize),
        ("rustos-compositor", "compositor", 0x8600_0000usize),
        ("rustos-terminal", "terminal", 0x8700_0000usize),
    ] {
        if let Some(repo) = repo(repos, name) {
            if repo.present {
                println!("building {} (riscv64) ...", name);
                let r = cargo_build_riscv_program(repo, bin, entry);
                let ok = r.status == StepStatus::Pass;
                results.push(r);
                if ok {
                    // The allocator wiring check (Batch 9 exit(1)
                    // bug), one arch over: llvm-nm, not host nm.
                    println!("verifying {} allocator wiring (riscv64) ...", name);
                    results.push(verify_program_allocator_for_target(
                        repo,
                        bin,
                        "riscv64gc-unknown-none-elf",
                    ));
                }
            }
        }
    }
}

/// Run every crate's host test suite under `root` and report
/// per-crate results.
/// Headless gate; covers the UI crates' logic.
fn do_test(root: &Path) -> (Vec<RepoResult>, bool) {
    let repos = discover_repos(root);
    let mut results = Vec::new();
    for r in &repos {
        if r.present {
            println!("testing {} ...", r.name);
            results.push(cargo_test(r));
        } else {
            results.push(RepoResult::skipped(&r.name, &r.path));
        }
    }
    let failed = any_failed(&results);
    (results, failed)
}

/// The riscv64 cross-checks (Phase 0 of the RISC-V port): `cargo
/// check --target riscv64gc-unknown-none-elf` for every repo in
/// [`RISCV_CHECK_REPOS`], in that order. This is the proof the
/// shared crates really are shared — not a second test suite (the
/// host suites above already cover behaviour).
fn do_riscv_checks(root: &Path) -> (Vec<RepoResult>, bool) {
    let repos = discover_repos(root);
    let mut results = Vec::new();
    for name in RISCV_CHECK_REPOS {
        match repos.iter().find(|r| r.name == *name) {
            Some(r) if r.present => {
                println!("checking {} for riscv64 ...", r.name);
                results.push(cargo_check_riscv(r));
            }
            Some(r) => results.push(RepoResult::skipped(
                &format!("{name} (riscv64)"),
                &r.path,
            )),
            None => results.push(RepoResult::skipped(
                &format!("{name} (riscv64)"),
                &root.join(name),
            )),
        }
    }
    let failed = any_failed(&results);
    (results, failed)
}

/// Parse `--arch <x86_64|riscv64|all>`; `default` when absent.
/// Anything else is an error (exit 2 with usage).
fn parse_arch(rest: &[String], default: &'static str) -> Result<&'static str, String> {
    match flag(rest, "--arch").as_deref() {
        None => Ok(default),
        Some("x86_64") => Ok("x86_64"),
        Some("riscv64") => Ok("riscv64"),
        Some("all") => Ok("all"),
        Some(other) => Err(format!(
            "unknown --arch '{other}' (want x86_64, riscv64, or all)"
        )),
    }
}

/// Build a bootable disk image.
/// The bootable path uses `rustos-bootloader` (if present): its CLI
/// wraps the `bootloader` crate's `DiskImageBuilder`, which embeds
/// `efi/boot/bootx64.efi` + the kernel + `boot.json` on a GPT disk —
/// the image OVMF boots without intervention. Only when that repo is
/// missing do we fall back to `rustos-image`, whose ESP holds just
/// the kernel file and is NOT UEFI-bootable on its own (it is a
/// correctly partitioned container, not a bootable disk).
/// Returns a RepoResult named "image".
/// Append the seeded RUSTFS partition to a freshly built disk
/// image (Batch 15). Builds the 8 MiB rustfs image seeded with
/// [`rustos_build::DISK_SEED_FILES`], writes it next to disk.img
/// as `rustfs.img` (kept and inspectable), and runs
/// `rustos-image append-rustfs` against the built disk. The
/// kernel mounts that partition at boot as its writable root fs.
/// A failure here fails the image step loudly: an image without
/// its disk partition would boot with the ramdisk as root and
/// `write` answering `-EBADF` with no visible cause.
fn append_rustfs(root: &Path, image: &Path) -> Result<String, String> {
    let repos = discover_repos(root);
    let image_repo = match repo(&repos, "rustos-image") {
        Some(r) if r.present => r,
        _ => {
            return Err(format!(
                "rustos-image missing: cannot append the RUSTFS partition to {}",
                image.display()
            ));
        }
    };
    let rustfs_path = root.join("rustfs.img");
    let rustfs_image = rustos_build::build_diskfs_image()?;
    if let Err(e) = std::fs::write(&rustfs_path, &rustfs_image) {
        return Err(format!(
            "cannot write rustfs {}: {}",
            rustfs_path.display(),
            e
        ));
    }
    let image_s = image.to_string_lossy().into_owned();
    let rustfs_s = rustfs_path.to_string_lossy().into_owned();
    match run_command(
        &image_repo.path,
        "cargo",
        &[
            "run",
            "--quiet",
            "--",
            "append-rustfs",
            "--image",
            &image_s,
            "--rustfs",
            &rustfs_s,
        ],
    ) {
        Ok((true, tail)) => Ok(format!(
            "{} (rustfs.img {} bytes, {} seed files)",
            tail.lines().next().unwrap_or("").trim(),
            rustfs_image.len(),
            rustos_build::DISK_SEED_FILES.len()
        )),
        Ok((false, tail)) => Err(format!(
            "rustos-image append-rustfs failed: {}",
            tail.lines().last().unwrap_or("").trim()
        )),
        Err(e) => Err(e),
    }
}

/// Build the riscv64 disk image (Phase 5): a GPT disk whose only
/// partition is the seeded RUSTFS image — `disk-riscv.img` next
/// to `disk.img`. Builds the same 8 MiB rustfs image as the x86
/// flow ([`rustos_build::DISK_SEED_FILES`], written next to
/// disk.img as `rustfs.img` — the same file `append_rustfs`
/// writes, same content) and runs `rustos-image
/// build-rustfs-disk` against it. No ESP: QEMU `virt` boots the
/// kernel directly with `-kernel`, so the disk is data only.
/// Returns a RepoResult named "disk-riscv". A failure here fails
/// the riscv build loudly: an image without its disk partition
/// would boot with no root fs and every file command answering
/// `-ENOENT` with no visible cause.
fn build_riscv_disk(root: &Path) -> RepoResult {
    let repos = discover_repos(root);
    let image_repo = match repo(&repos, "rustos-image") {
        Some(r) if r.present => r,
        _ => {
            return RepoResult::fail(
                "disk-riscv",
                "rustos-image missing: cannot build the riscv64 disk image",
            );
        }
    };
    let rustfs_path = root.join("rustfs.img");
    let rustfs_image = match rustos_build::build_diskfs_image() {
        Ok(img) => img,
        Err(e) => return RepoResult::fail("disk-riscv", &e),
    };
    if let Err(e) = std::fs::write(&rustfs_path, &rustfs_image) {
        return RepoResult::fail(
            "disk-riscv",
            &format!("cannot write rustfs {}: {}", rustfs_path.display(), e),
        );
    }
    let out = root.join("disk-riscv.img");
    let out_s = out.to_string_lossy().into_owned();
    let rustfs_s = rustfs_path.to_string_lossy().into_owned();
    match run_command(
        &image_repo.path,
        "cargo",
        &[
            "run",
            "--quiet",
            "--",
            "build-rustfs-disk",
            "--rustfs",
            &rustfs_s,
            "--out",
            &out_s,
        ],
    ) {
        Ok((true, tail)) => RepoResult::pass(
            "disk-riscv",
            &format!(
                "{} (rustfs.img {} bytes, {} seed files)",
                tail.lines().next().unwrap_or("").trim(),
                rustfs_image.len(),
                rustos_build::DISK_SEED_FILES.len()
            ),
        ),
        Ok((false, tail)) => RepoResult::fail(
            "disk-riscv",
            &format!(
                "rustos-image build-rustfs-disk failed: {}",
                tail.lines().last().unwrap_or("").trim()
            ),
        ),
        Err(e) => RepoResult::fail("disk-riscv", &e),
    }
}

/// Build the bootable disk image (kernel plus rustfs) under `root`.
/// Headless; the image is what boots into the UI.
fn do_image(root: &Path, kernel_arg: Option<&str>, size_mb: u64) -> RepoResult {
    let repos = discover_repos(root);
    // Resolve the kernel: explicit --kernel, else a built kernel binary.
    // The kernel builds for x86_64-unknown-none (see its .cargo/config),
    // so the binary lives under target/x86_64-unknown-none/debug/;
    // the plain target/debug/ path is kept as a fallback.
    let kernel_path: Option<PathBuf> = if let Some(k) = kernel_arg {
        Some(PathBuf::from(k))
    } else {
        let triple = root.join("rustos-kernel/target/x86_64-unknown-none/debug/rustos-kernel");
        let plain = root.join("rustos-kernel/target/debug/rustos-kernel");
        if triple.is_file() {
            Some(triple)
        } else if plain.is_file() {
            Some(plain)
        } else {
            None
        }
    };
    let out = root.join("disk.img");
    let out_s = out.to_string_lossy().into_owned();
    if let Some(boot) = repo(&repos, "rustos-bootloader") {
        if boot.present {
            // The bootloader path validates the ELF, so a placeholder
            // fake kernel cannot be used here: a missing kernel is a
            // clear failure, not a silently unbootable image.
            let Some(kernel_path) = kernel_path else {
                return RepoResult::fail(
                    "image",
                    "kernel not found: build rustos-kernel first, or pass --kernel <elf>",
                );
            };
            // The ramdisk (Batch 14): build the 1 MiB rustfs image
            // seeded with the four files, write it next to disk.img
            // as ramdisk.img (kept and inspectable), and hand it to
            // the bootloader CLI as --ramdisk — the UEFI stage loads
            // it and the kernel installs it as its read-only root
            // fs. A build error here fails the image step loudly:
            // an image without its ramdisk would boot a shell whose
            // `ls` / `cat` answer -ENOENT with no visible cause.
            let ramdisk_path = root.join("ramdisk.img");
            let ramdisk_image = match rustos_build::build_ramdisk_image() {
                Ok(image) => image,
                Err(e) => return RepoResult::fail("image", &e),
            };
            if let Err(e) = std::fs::write(&ramdisk_path, &ramdisk_image) {
                return RepoResult::fail(
                    "image",
                    &format!(
                        "cannot write ramdisk {}: {}",
                        ramdisk_path.display(),
                        e
                    ),
                );
            }
            let kernel_s = kernel_path.to_string_lossy().into_owned();
            let ramdisk_s = ramdisk_path.to_string_lossy().into_owned();
            return match run_command(
                &boot.path,
                "cargo",
                &[
                    "run",
                    "--quiet",
                    "--",
                    "--kernel",
                    &kernel_s,
                    "--out",
                    &out_s,
                    "--ramdisk",
                    &ramdisk_s,
                ],
            ) {
                Ok((true, tail)) => match append_rustfs(root, &out) {
                    Ok(detail) => RepoResult::pass(
                        "image",
                        &format!(
                            "bootable UEFI/GPT {} via rustos-bootloader ({}; ramdisk {} ({} bytes, {} seed files); {}; --size-mb ignored: sized from content)",
                            out.display(),
                            tail.lines().next().unwrap_or("").trim(),
                            ramdisk_path.display(),
                            ramdisk_image.len(),
                            rustos_build::RAMDISK_SEED_FILES.len(),
                            detail,
                        ),
                    ),
                    Err(e) => RepoResult::fail("image", &e),
                },
                Ok((false, tail)) => RepoResult::fail(
                    "image",
                    &format!(
                        "rustos-bootloader failed: {}",
                        tail.lines().last().unwrap_or("").trim()
                    ),
                ),
                Err(e) => RepoResult::fail("image", &e),
            };
        }
    }
    // Fallback: rustos-image only (kernel-only ESP, not UEFI-bootable).
    let image_repo = match repo(&repos, "rustos-image") {
        Some(r) if r.present => r,
        _ => return RepoResult::skipped("image", &root.join("rustos-image")),
    };
    let kernel_path: PathBuf = match kernel_path {
        Some(k) => k,
        None => {
            // No kernel repo: generated placeholder, demoable only.
            let tmp = std::env::temp_dir().join(format!(
                "rustos-placeholder-kernel-{}.efi",
                std::process::id()
            ));
            let mut data = vec![0x7F, b'E', b'L', b'F', 2, 1, 1, 0];
            data.resize(4096, 0xAA);
            if std::fs::write(&tmp, &data).is_err() {
                return RepoResult::fail("image", "could not write placeholder kernel");
            }
            tmp
        }
    };
    if !kernel_path.is_file() {
        return RepoResult::fail(
            "image",
            &format!("kernel not found: {}", kernel_path.display()),
        );
    }
    let size = size_mb.to_string();
    let kernel_s = kernel_path.to_string_lossy().into_owned();
    match run_command(
        &image_repo.path,
        "cargo",
        &[
            "run",
            "--quiet",
            "--",
            "build",
            "--kernel",
            &kernel_s,
            "--out",
            &out_s,
            "--size-mb",
            &size,
        ],
    ) {
        Ok((true, _)) => match append_rustfs(root, &out) {
            Ok(detail) => RepoResult::pass(
                "image",
                &format!(
                    "built {} ({} MiB) from {} via rustos-image (kernel-only ESP: NOT UEFI-bootable, use rustos-bootloader); {}",
                    out.display(),
                    size_mb,
                    kernel_path.display(),
                    detail
                ),
            ),
            Err(e) => RepoResult::fail("image", &e),
        },
        Ok((false, tail)) => RepoResult::fail("image", &format!("rustos-image failed: {}", tail.lines().last().unwrap_or("").trim())),
        Err(e) => RepoResult::fail("image", &e),
    }
}

/// Dispatch test/build/image/run/clean for the tree and print the
/// summary.
/// Headless orchestrator; no UI surface of its own.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprint!("{}", usage());
        return ExitCode::from(2);
    }
    let rest = &args[2..];
    let root: PathBuf = flag(rest, "--root")
        .map(PathBuf::from)
        .unwrap_or_else(default_root);
    let size_mb: u64 = flag(rest, "--size-mb")
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    let sub = args[1].as_str();
    match sub {
        "test" => {
            let arch = match parse_arch(rest, "all") {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("error: {}", e);
                    eprint!("{}", usage());
                    return ExitCode::from(2);
                }
            };
            let mut results = Vec::new();
            let mut failed = false;
            if arch != "riscv64" {
                let (r, f) = do_test(&root);
                results.extend(r);
                failed |= f;
            }
            if arch != "x86_64" {
                let (r, f) = do_riscv_checks(&root);
                results.extend(r);
                failed |= f;
            }
            print!("{}", format_summary(&results));
            if failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        "build" => {
            let arch = match parse_arch(rest, "x86_64") {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("error: {}", e);
                    eprint!("{}", usage());
                    return ExitCode::from(2);
                }
            };
            let (mut results, mut failed) = match arch {
                // riscv64-only: no x86 flow at all — the riscv64
                // kernel binary (and so its image) is Phase 1.
                "riscv64" => (Vec::new(), false),
                _ => do_test(&root),
            };
            if arch != "x86_64" {
                let (r, f) = do_riscv_checks(&root);
                results.extend(r);
                failed |= f;
            }
            if arch == "riscv64" {
                // Phases 3–5: the riscv64 userspace programs first
                // (hello + sh + init + compositor + terminal — the kernel
                // embeds their ELFs), then
                // the riscv64 kernel ELF itself, then the riscv64 disk
                // image (Phase 5: a GPT disk with a single RUSTFS
                // partition, `disk-riscv.img` — no ESP, QEMU `virt`
                // boots the kernel directly with `-kernel <elf>`
                // plus `-drive file=disk-riscv.img … -device
                // virtio-blk-device,drive=hd0`). The cross-checks
                // above are the gate, the ELF + disk are the product.
                if !failed {
                    let repos = discover_repos(&root);
                    build_riscv_programs(&repos, &mut results);
                    match repo(&repos, "rustos-kernel") {
                        Some(kernel) if kernel.present => {
                            println!("building riscv64 kernel ...");
                            results.push(cargo_build_riscv_kernel(kernel));
                            if !any_failed(&results) {
                                println!("building riscv64 disk image ...");
                                results.push(build_riscv_disk(&root));
                            }
                        }
                        _ => results.push(RepoResult::skipped(
                            "rustos-kernel (riscv64 elf)",
                            &root.join("rustos-kernel"),
                        )),
                    }
                }
                print!("{}", format_summary(&results));
                if any_failed(&results) {
                    return ExitCode::from(1);
                }
                return ExitCode::SUCCESS;
            }
            if !failed {
                let repos = discover_repos(&root);
                // rustos-hello, rustos-sh, rustos-init,
                // rustos-compositor, and rustos-terminal FIRST: the
                // kernel's build.rs embeds all five ELFs, so the
                // kernel build must
                // find freshly built program binaries (otherwise
                // it embeds empty placeholders and boots without
                // userspace).
                if let Some(hello) = repo(&repos, "rustos-hello") {
                    if hello.present {
                        println!("building rustos-hello ...");
                        let r = cargo_build(hello);
                        let ok = r.status == StepStatus::Pass;
                        results.push(r);
                        if ok {
                            // The allocator wiring check (Batch 9
                            // exit(1) bug): the shipped binary must
                            // contain exactly one RustosAlloc static
                            // (libc's ALLOCATOR) — a program-local
                            // ALLOC would fail every allocation.
                            println!("verifying rustos-hello allocator wiring ...");
                            results.push(verify_program_allocator(hello, "hello"));
                        }
                    }
                }
                if let Some(sh) = repo(&repos, "rustos-sh") {
                    if sh.present {
                        println!("building rustos-sh ...");
                        let r = cargo_build(sh);
                        let ok = r.status == StepStatus::Pass;
                        results.push(r);
                        if ok {
                            println!("verifying rustos-sh allocator wiring ...");
                            results.push(verify_program_allocator(sh, "sh"));
                        }
                    }
                }
                if let Some(init) = repo(&repos, "rustos-init") {
                    if init.present {
                        println!("building rustos-init ...");
                        let r = cargo_build(init);
                        let ok = r.status == StepStatus::Pass;
                        results.push(r);
                        if ok {
                            println!("verifying rustos-init allocator wiring ...");
                            results.push(verify_program_allocator(init, "init"));
                        }
                    }
                }
                if let Some(compositor) = repo(&repos, "rustos-compositor") {
                    if compositor.present {
                        println!("building rustos-compositor ...");
                        let r = cargo_build(compositor);
                        let ok = r.status == StepStatus::Pass;
                        results.push(r);
                        if ok {
                            println!("verifying rustos-compositor allocator wiring ...");
                            results.push(verify_program_allocator(compositor, "compositor"));
                        }
                    }
                }
                if let Some(terminal) = repo(&repos, "rustos-terminal") {
                    if terminal.present {
                        println!("building rustos-terminal ...");
                        let r = cargo_build(terminal);
                        let ok = r.status == StepStatus::Pass;
                        results.push(r);
                        if ok {
                            println!("verifying rustos-terminal allocator wiring ...");
                            results.push(verify_program_allocator(terminal, "terminal"));
                        }
                    }
                }
                if let Some(kernel) = repo(&repos, "rustos-kernel") {
                    if kernel.present {
                        println!("building rustos-kernel ...");
                        results.push(cargo_build(kernel));
                    }
                }
                results.push(do_image(&root, None, size_mb));
                if arch == "all" {
                    // Phases 3–5: the riscv64 userspace programs
                    // first (the kernel embeds their ELFs), then
                    // the riscv64 kernel ELF, then the riscv64 disk
                    // image (`disk-riscv.img`, Phase 5) — the x86
                    // flow above is the regression gate, these are
                    // the new products. The kernel ELF boots
                    // directly under QEMU `-kernel <elf>` with the
                    // disk attached as a virtio-blk device.
                    build_riscv_programs(&repos, &mut results);
                    if let Some(kernel) = repo(&repos, "rustos-kernel") {
                        if kernel.present {
                            println!("building riscv64 kernel ...");
                            results.push(cargo_build_riscv_kernel(kernel));
                            if !any_failed(&results) {
                                println!("building riscv64 disk image ...");
                                results.push(build_riscv_disk(&root));
                            }
                        }
                    }
                }
            } else {
                results.push(RepoResult::skipped("image", &root.join("rustos-image")));
            }
            print!("{}", format_summary(&results));
            if any_failed(&results) {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        "image" => {
            let kernel = flag(rest, "--kernel");
            let r = do_image(&root, kernel.as_deref(), size_mb);
            print!("{}", format_summary(std::slice::from_ref(&r)));
            if r.status == StepStatus::Fail {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        "run" => {
            let image: PathBuf = flag(rest, "--image")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("disk.img"));
            let timeout: u64 = flag(rest, "--timeout")
                .and_then(|v| v.parse().ok())
                .unwrap_or(10);
            let repos = discover_repos(&root);
            let runner = repo(&repos, "rustos-runner");
            if !image.is_file() {
                println!("run: SKIPPED — no image at {} (run `rustos-build image` first)", image.display());
                return ExitCode::SUCCESS;
            }
            if runner.map(|r| r.present).unwrap_or(false) {
                match find_on_path("qemu-system-x86_64") {
                    Some(p) => println!("QEMU found: {}", p),
                    None => {
                        println!("run: SKIPPED — QEMU (qemu-system-x86_64) is not installed.");
                        println!("  Debian/Ubuntu: sudo apt install qemu-system-x86");
                        println!("  Then re-run: rustos-build run --image {}", image.display());
                        return ExitCode::SUCCESS;
                    }
                }
                let img_s = image.to_string_lossy().into_owned();
                let to_s = timeout.to_string();
                let log = root.join("serial.log");
                let log_s = log.to_string_lossy().into_owned();
                let mut run_args: Vec<String> = vec![
                    "run".to_string(),
                    "--quiet".to_string(),
                    "--".to_string(),
                    "run".to_string(),
                    "--image".to_string(),
                    img_s,
                    "--timeout".to_string(),
                    to_s,
                    "--serial-log".to_string(),
                    log_s,
                ];
                // UEFI boot: forward --ovmf (and any explicit firmware
                // paths) to the runner; without it QEMU boots SeaBIOS.
                if rest.iter().any(|a| a == "--ovmf") {
                    run_args.push("--ovmf".to_string());
                }
                if let Some(c) = flag(rest, "--ovmf-code") {
                    run_args.push("--ovmf-code".to_string());
                    run_args.push(c);
                }
                if let Some(v) = flag(rest, "--ovmf-vars") {
                    run_args.push("--ovmf-vars".to_string());
                    run_args.push(v);
                }
                let run_refs: Vec<&str> =
                    run_args.iter().map(|s| s.as_str()).collect();
                match run_command(&runner.unwrap().path, "cargo", &run_refs) {
                    Ok((ok, tail)) => {
                        println!("{}", tail.lines().last().unwrap_or(""));
                        if ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
                    }
                    Err(e) => {
                        eprintln!("error: {}", e);
                        ExitCode::from(1)
                    }
                }
            } else {
                println!("run: SKIPPED — rustos-runner is missing at {}", root.join("rustos-runner").display());
                ExitCode::SUCCESS
            }
        }
        "clean" => {
            let repos = discover_repos(&root);
            let mut results = Vec::new();
            for r in &repos {
                results.push(cargo_clean(r));
            }
            print!("{}", format_summary(&results));
            if any_failed(&results) {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        "-h" | "--help" | "help" => {
            print!("{}", usage());
            let _ = REPO_ORDER;
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("error: unknown subcommand '{}'", other);
            eprint!("{}", usage());
            ExitCode::from(2)
        }
    }
}
