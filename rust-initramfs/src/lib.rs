//! `rust-initramfs` — build and check the Linux-target initramfs.
//!
//! This crate belongs to the **Linux session stack** of RustOS
//! (the fusion direction: a Linux kernel + `rust-init` as PID 1 +
//! seat + compositor + shell + terminal). It has nothing to do
//! with the bare-metal `rustos-kernel`, which embeds its userspace
//! ELFs directly and has no initramfs — no Linux assumption from
//! here (syscalls, `/proc`, seccomp, DRM) leaks into that kernel.
//!
//! The problem it solves: `rust-terminal` runs `/bin/sh` in a
//! pty, and in the QEMU guest that shell has to come from the
//! initramfs. Until now there was no initramfs at all in this
//! repo — no cpio writer, no rootfs layout, no way to say whether
//! a rootfs was even bootable. A dynamically linked `/bin/sh`
//! (or `/init`) fails at boot with the same silent `-2` the
//! supervisor hit for a dynamic `rust-init`: a bare initramfs
//! has no dynamic loader, so both binaries **must** be static.
//!
//! What this crate does, all std-only and host-testable:
//!
//! * writes a deterministic `newc` cpio archive from a rootfs
//!   directory ([`build_archive`]), the format the Linux kernel
//!   unpacks as its initramfs;
//! * parses a `newc` archive back ([`parse_cpio`]) so `check`
//!   and `list` can inspect what was actually packed;
//! * checks whether a binary is statically linked by reading
//!   its ELF program headers ([`elf_linkage`] — a binary with a
//!   `PT_INTERP` segment is dynamic);
//! * validates a rootfs or an archive ([`validate_rootfs`],
//!   [`validate_entries`]): `/init` and `/bin/sh` must exist,
//!   be executable, and be static ELFs; the desktop binaries
//!   and the service manifest are warnings, not errors, so a
//!   minimal shell-only rootfs still validates.
//!
//! Determinism: archives are byte-identical for the same
//! rootfs — entries sorted, inode numbers sequential from 1,
//! uid/gid 0, mtime 0. (The kernel unpacks as root, so the
//! archive's uid/gid are 0 by construction, not copied from
//! whatever user built it on a dev host.)
//!
//! Deliberately **not** here: gzip (the kernel accepts an
//! uncompressed initramfs via `-initrd`; `gzip -9` the `.cpio`
//! afterwards if size matters), device nodes (devtmpfs, mounted
//! by `rust-init` Stage 0, provides `/dev`), and downloading
//! BusyBox (see `scripts/fetch-busybox.sh` and the README —
//! building it needs a cross toolchain and network, neither of
//! which exists in this sandbox).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The cpio magic for the `newc` format, the only format the
/// Linux kernel's initramfs unpacker accepts.
const NEWC_MAGIC: &[u8; 6] = b"070701";
/// Size of a `newc` header: 6 magic bytes + 13 eight-hex-digit fields.
const HEADER_LEN: usize = 110;
/// Name of the trailer entry that terminates every archive.
const TRAILER_NAME: &str = "TRAILER!!!";

/// One entry in an initramfs archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpioEntry {
    /// Archive path, relative, no leading `/` (e.g. `"bin/sh"`).
    pub name: String,
    /// Full Unix mode: file-type bits plus permission bits
    /// (e.g. `0o100755` for an executable file).
    pub mode: u32,
    /// File contents. Empty for directories and symlinks.
    pub data: Vec<u8>,
    /// Symlink target, for symlink entries only.
    pub target: Option<String>,
}

impl CpioEntry {
    /// A regular file entry.
    pub fn file(name: &str, mode: u32, data: Vec<u8>) -> Self {
        CpioEntry {
            name: name.to_string(),
            mode: 0o100000 | (mode & 0o7777),
            data,
            target: None,
        }
    }

    /// A directory entry.
    pub fn dir(name: &str, mode: u32) -> Self {
        CpioEntry {
            name: name.to_string(),
            mode: 0o040000 | (mode & 0o7777),
            data: Vec::new(),
            target: None,
        }
    }

    /// A symlink entry.
    pub fn symlink(name: &str, target: &str) -> Self {
        CpioEntry {
            name: name.to_string(),
            mode: 0o120777,
            data: Vec::new(),
            target: Some(target.to_string()),
        }
    }

    /// True for a directory entry.
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }

    /// True for a symlink entry.
    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }

    /// True for a regular-file entry.
    pub fn is_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
}

fn pad4(len: usize) -> usize {
    (4 - (len % 4)) % 4
}

fn hex8(value: u64) -> String {
    format!("{value:08x}")
}

/// Write `entries` as a `newc` cpio archive.
///
/// Entries are written in the order given; callers that want a
/// deterministic archive should sort them first (see
/// [`collect_rootfs`], which sorts). A trailer entry is always
/// appended, and the archive is padded to a multiple of 512
/// bytes afterwards, as the kernel's unpacker expects.
pub fn write_cpio(entries: &[CpioEntry], out: &mut impl Write) -> io::Result<()> {
    for (ino, entry) in (1_u64..).zip(entries.iter()) {
        write_entry(entry, ino, out)?;
    }
    // The trailer: inode 0, empty, name "TRAILER!!!".
    let trailer = CpioEntry {
        name: TRAILER_NAME.to_string(),
        mode: 0,
        data: Vec::new(),
        target: None,
    };
    write_entry(&trailer, 0, out)?;
    // Pad the whole archive to 512 bytes.
    let written = total_written(entries);
    let pad = (512 - (written % 512)) % 512;
    out.write_all(&vec![0u8; pad])?;
    Ok(())
}

/// Bytes `write_cpio` writes for `entries` plus the trailer,
/// before the final 512-byte padding. Kept as a helper so the
/// padding calculation stays in one place.
fn total_written(entries: &[CpioEntry]) -> usize {
    let mut total = 0;
    for entry in entries {
        total += entry_bytes(entry);
    }
    total += entry_bytes(&CpioEntry {
        name: TRAILER_NAME.to_string(),
        mode: 0,
        data: Vec::new(),
        target: None,
    });
    total
}

/// A symlink's target is stored as the entry's data in cpio;
/// a file's data is its contents; a directory has none.
fn payload(entry: &CpioEntry) -> &[u8] {
    match &entry.target {
        Some(target) => target.as_bytes(),
        None => &entry.data,
    }
}

fn entry_bytes(entry: &CpioEntry) -> usize {
    let namesize = entry.name.len() + 1;
    let filesize = payload(entry).len();
    HEADER_LEN + namesize + pad4(HEADER_LEN + namesize) + filesize + pad4(filesize)
}

fn write_entry(entry: &CpioEntry, ino: u64, out: &mut impl Write) -> io::Result<()> {
    let namesize = entry.name.len() + 1;
    let data = payload(entry);
    let filesize = data.len() as u64;
    let mut header = String::with_capacity(HEADER_LEN);
    header.push_str("070701");
    header.push_str(&hex8(ino));
    header.push_str(&hex8(u64::from(entry.mode)));
    header.push_str(&hex8(0)); // uid
    header.push_str(&hex8(0)); // gid
    header.push_str(&hex8(1)); // nlink
    header.push_str(&hex8(0)); // mtime
    header.push_str(&hex8(filesize));
    header.push_str(&hex8(0)); // devmajor
    header.push_str(&hex8(0)); // devminor
    header.push_str(&hex8(0)); // rdevmajor
    header.push_str(&hex8(0)); // rdevminor
    header.push_str(&hex8(namesize as u64));
    header.push_str(&hex8(0)); // check (always 0 in newc)
    debug_assert_eq!(header.len(), HEADER_LEN);
    out.write_all(header.as_bytes())?;
    out.write_all(entry.name.as_bytes())?;
    out.write_all(&[0])?;
    out.write_all(&vec![0u8; pad4(HEADER_LEN + namesize)])?;
    out.write_all(data)?;
    out.write_all(&vec![0u8; pad4(data.len())])?;
    Ok(())
}

fn parse_hex(field: &[u8]) -> Result<u64, String> {
    let text =
        std::str::from_utf8(field).map_err(|_| "cpio header field is not ASCII".to_string())?;
    u64::from_str_radix(text, 16).map_err(|_| format!("cpio header field {text:?} is not hex"))
}

/// Parse a `newc` cpio archive.
///
/// Strict: bad magic, a truncated header/name/data, a missing
/// trailer, a duplicate name, or an entry type other than file,
/// directory, or symlink is an error — a half-parsed initramfs
/// is worse than no initramfs, because the kernel would fail
/// at boot with no useful message.
pub fn parse_cpio(bytes: &[u8]) -> Result<Vec<CpioEntry>, String> {
    let mut entries = Vec::new();
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    let mut offset = 0usize;
    let mut saw_trailer = false;

    while offset + HEADER_LEN <= bytes.len() {
        if &bytes[offset..offset + 6] != NEWC_MAGIC {
            return Err(format!(
                "bad cpio magic at offset {offset}: expected \"070701\""
            ));
        }
        let header = &bytes[offset..offset + HEADER_LEN];
        let field = |n: usize| parse_hex(&header[6 + n * 8..6 + (n + 1) * 8]);
        // Field order: ino, mode, uid, gid, nlink, mtime,
        // filesize, devmajor, devminor, rdevmajor, rdevminor,
        // namesize, check.
        let mode = field(1)? as u32;
        let filesize = field(6)? as usize;
        let namesize = field(11)? as usize;
        if namesize == 0 {
            return Err(format!("cpio entry at offset {offset} has an empty name"));
        }
        let name_start = offset + HEADER_LEN;
        let name_end = name_start + namesize;
        if name_end > bytes.len() {
            return Err(format!(
                "truncated cpio name at offset {offset} (namesize {namesize})"
            ));
        }
        let raw_name = &bytes[name_start..name_end];
        if raw_name[namesize - 1] != 0 {
            return Err(format!(
                "cpio name at offset {offset} is not NUL-terminated"
            ));
        }
        let name = String::from_utf8_lossy(&raw_name[..namesize - 1]).into_owned();
        let data_start = name_end + pad4(HEADER_LEN + namesize);
        let data_end = data_start + filesize;
        if data_end > bytes.len() {
            return Err(format!(
                "truncated cpio data for {name:?} at offset {offset} (filesize {filesize})"
            ));
        }
        if name == TRAILER_NAME {
            if filesize != 0 {
                return Err("cpio trailer has a non-zero size".to_string());
            }
            saw_trailer = true;
            break;
        }
        if seen.insert(name.clone(), ()).is_some() {
            return Err(format!("duplicate cpio entry {name:?}"));
        }
        let file_type = mode & 0o170000;
        let entry = match file_type {
            0o040000 => CpioEntry::dir(&name, mode),
            0o100000 => CpioEntry::file(&name, mode, bytes[data_start..data_end].to_vec()),
            0o120000 => {
                let target_bytes = &bytes[data_start..data_end];
                let target = String::from_utf8_lossy(target_bytes).into_owned();
                CpioEntry::symlink(&name, &target)
            }
            other => {
                return Err(format!(
                    "unsupported cpio entry type {other:o} for {name:?} (only files, directories, and symlinks belong in an initramfs)"
                ));
            }
        };
        entries.push(entry);
        offset = data_end + pad4(filesize);
    }

    if !saw_trailer {
        return Err("cpio archive has no TRAILER!!! entry".to_string());
    }
    Ok(entries)
}

/// Collect a rootfs directory into archive entries, sorted so
/// the archive is deterministic: directories before their
/// contents (a parent sorts before its children by name), and
/// siblings in lexicographic order.
///
/// A file named `.keep` is skipped: it exists only so the
/// skeleton's empty directories survive in git, and it must
/// never be packed into a boot image.
pub fn collect_rootfs(root: &Path) -> io::Result<Vec<CpioEntry>> {
    let mut entries = Vec::new();
    collect_dir(root, "", &mut entries)?;
    Ok(entries)
}

fn collect_dir(dir: &Path, prefix: &str, out: &mut Vec<CpioEntry>) -> io::Result<()> {
    let mut children: Vec<PathBuf> = Vec::new();
    for child in fs::read_dir(dir)? {
        children.push(child?.path());
    }
    children.sort();
    for child in children {
        let file_name = child
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if file_name == ".keep" {
            continue;
        }
        let name = if prefix.is_empty() {
            file_name.clone()
        } else {
            format!("{prefix}/{file_name}")
        };
        let meta = fs::symlink_metadata(&child)?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o7777
        };
        #[cfg(not(unix))]
        let mode = 0o755;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&child)?;
            out.push(CpioEntry::symlink(&name, &target.to_string_lossy()));
        } else if meta.is_dir() {
            out.push(CpioEntry::dir(&name, mode));
            collect_dir(&child, &name, out)?;
        } else if meta.is_file() {
            out.push(CpioEntry::file(&name, mode, fs::read(&child)?));
        }
        // Anything else (fifo, socket, device) is skipped: it
        // has no place in an initramfs — /dev comes from
        // devtmpfs, mounted by rust-init Stage 0.
    }
    Ok(())
}

/// Build a `newc` cpio archive from a rootfs directory.
pub fn build_archive(root: &Path) -> io::Result<Vec<u8>> {
    let entries = collect_rootfs(root)?;
    let mut bytes = Vec::new();
    write_cpio(&entries, &mut bytes)?;
    Ok(bytes)
}

// ---------------------------------------------------------------------
// ELF static-link check
// ---------------------------------------------------------------------

/// What an ELF binary's program headers say about linking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElfLinkage {
    /// Not an ELF file (bad magic, truncated, or an
    /// unsupported class/data encoding).
    NotElf,
    /// An ELF with no `PT_INTERP` segment: statically linked.
    Static,
    /// An ELF with a `PT_INTERP` segment: dynamically linked,
    /// and the interpreter path is the payload (e.g.
    /// `/lib/ld-musl-riscv64.so.1`). A bare initramfs has no
    /// such interpreter, so this binary cannot exec there.
    Dynamic(String),
}

fn read_u16(bytes: &[u8], offset: usize, big_endian: bool) -> Option<u16> {
    let b = bytes.get(offset..offset + 2)?;
    Some(if big_endian {
        u16::from_be_bytes([b[0], b[1]])
    } else {
        u16::from_le_bytes([b[0], b[1]])
    })
}

fn read_u32(bytes: &[u8], offset: usize, big_endian: bool) -> Option<u32> {
    let b = bytes.get(offset..offset + 4)?;
    Some(if big_endian {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    })
}

fn read_u64(bytes: &[u8], offset: usize, big_endian: bool) -> Option<u64> {
    let b = bytes.get(offset..offset + 8)?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(b);
    Some(if big_endian {
        u64::from_be_bytes(arr)
    } else {
        u64::from_le_bytes(arr)
    })
}

/// Inspect an ELF binary's program headers for a `PT_INTERP`
/// segment. Handles ELF32 and ELF64, little- and big-endian.
/// Anything malformed is [`ElfLinkage::NotElf`] — callers
/// treat that as "cannot be trusted to exec", not as static.
pub fn elf_linkage(bytes: &[u8]) -> ElfLinkage {
    if bytes.len() < 16 || &bytes[0..4] != b"\x7fELF" {
        return ElfLinkage::NotElf;
    }
    let class = bytes[4]; // 1 = ELF32, 2 = ELF64
    let data = bytes[5]; // 1 = little-endian, 2 = big-endian
    if class != 1 && class != 2 {
        return ElfLinkage::NotElf;
    }
    if data != 1 && data != 2 {
        return ElfLinkage::NotElf;
    }
    let big_endian = data == 2;
    let is64 = class == 2;
    let (phoff, phentsize, phnum) = if is64 {
        let Some(phoff) = read_u64(bytes, 32, big_endian) else {
            return ElfLinkage::NotElf;
        };
        let Some(phentsize) = read_u16(bytes, 54, big_endian) else {
            return ElfLinkage::NotElf;
        };
        let Some(phnum) = read_u16(bytes, 56, big_endian) else {
            return ElfLinkage::NotElf;
        };
        (phoff as usize, phentsize as usize, phnum as usize)
    } else {
        let Some(phoff) = read_u32(bytes, 28, big_endian) else {
            return ElfLinkage::NotElf;
        };
        let Some(phentsize) = read_u16(bytes, 42, big_endian) else {
            return ElfLinkage::NotElf;
        };
        let Some(phnum) = read_u16(bytes, 44, big_endian) else {
            return ElfLinkage::NotElf;
        };
        (phoff as usize, phentsize as usize, phnum as usize)
    };
    if phnum == 0 || phentsize == 0 {
        return ElfLinkage::NotElf;
    }
    for i in 0..phnum {
        let off = phoff + i * phentsize;
        let Some(p_type) = read_u32(bytes, off, big_endian) else {
            return ElfLinkage::NotElf;
        };
        if p_type != 3 {
            // PT_INTERP
            continue;
        }
        let (p_offset, p_filesz) = if is64 {
            let Some(p_offset) = read_u64(bytes, off + 8, big_endian) else {
                return ElfLinkage::NotElf;
            };
            let Some(p_filesz) = read_u64(bytes, off + 32, big_endian) else {
                return ElfLinkage::NotElf;
            };
            (p_offset as usize, p_filesz as usize)
        } else {
            let Some(p_offset) = read_u32(bytes, off + 4, big_endian) else {
                return ElfLinkage::NotElf;
            };
            let Some(p_filesz) = read_u32(bytes, off + 16, big_endian) else {
                return ElfLinkage::NotElf;
            };
            (p_offset as usize, p_filesz as usize)
        };
        let Some(interp) = bytes.get(p_offset..p_offset + p_filesz) else {
            return ElfLinkage::NotElf;
        };
        let text = interp
            .iter()
            .take_while(|&&b| b != 0)
            .copied()
            .collect::<Vec<u8>>();
        return ElfLinkage::Dynamic(String::from_utf8_lossy(&text).into_owned());
    }
    ElfLinkage::Static
}

// ---------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------

/// The result of validating a rootfs or an archive.
///
/// Errors are the things that make the guest fail to boot or
/// the terminal fail to spawn a shell; warnings are the things
/// that make a service fail to spawn or fall back to defaults.
/// A rootfs with warnings still builds — `build` prints them
/// and continues — but one with errors does not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validation {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Validation {
    /// True when there are no errors (warnings are allowed).
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Desktop binaries the Linux session stack expects in
/// `/bin`, with what breaks when each is missing.
const EXPECTED_BINARIES: &[(&str, &str)] = &[
    ("bin/rust-seat", "the seat-manager service cannot start"),
    (
        "bin/rust-services",
        "the capability gate cannot start (desktop session)",
    ),
    (
        "bin/rust-shell-host",
        "provision + shell-host cannot start (desktop session)",
    ),
    (
        "bin/tok-ui-runtime",
        "the desktop shell runtime cannot start",
    ),
    ("bin/rust-compositor", "the compositor service cannot start"),
    ("bin/rust-shell", "the launcher service cannot start"),
    ("bin/rust-terminal", "the terminal service cannot start"),
];

/// Resolve `name` through symlinks inside `entries`, up to 8
/// hops. An absolute target (`/bin/busybox`) is resolved from
/// the archive root; a relative target (`busybox`) from the
/// entry's own directory. Returns the resolved entry, or
/// `None` for a missing name or a dangling/looping symlink.
fn resolve<'a>(entries: &'a [CpioEntry], name: &str) -> Option<&'a CpioEntry> {
    let mut current = name.to_string();
    for _ in 0..8 {
        let entry = entries.iter().find(|e| e.name == current)?;
        match &entry.target {
            None => return Some(entry),
            Some(target) => {
                if target.starts_with('/') {
                    current = target.trim_start_matches('/').to_string();
                } else {
                    let parent = match current.rfind('/') {
                        Some(idx) => &current[..idx],
                        None => "",
                    };
                    current = if parent.is_empty() {
                        target.clone()
                    } else {
                        format!("{parent}/{target}")
                    };
                    // Normalise `.` and `..` lexically.
                    let mut parts: Vec<&str> = Vec::new();
                    for part in current.split('/') {
                        match part {
                            "" | "." => {}
                            ".." => {
                                parts.pop();
                            }
                            p => parts.push(p),
                        }
                    }
                    current = parts.join("/");
                }
            }
        }
    }
    None
}

fn check_executable(entries: &[CpioEntry], path: &str, label: &str, out: &mut Validation) {
    let Some(entry) = entries.iter().find(|e| e.name == path) else {
        out.errors.push(format!(
            "{label} is missing: {path} is not in the initramfs"
        ));
        return;
    };
    let Some(resolved) = resolve(entries, path) else {
        out.errors.push(format!(
            "{label} is a dangling symlink: {path} -> {}",
            entry.target.as_deref().unwrap_or("")
        ));
        return;
    };
    if !resolved.is_file() {
        out.errors.push(format!(
            "{label} is not a file: {path} resolves to {}",
            resolved.name
        ));
        return;
    }
    if resolved.mode & 0o111 == 0 {
        out.errors.push(format!(
            "{label} is not executable: {path} (mode {:o})",
            resolved.mode & 0o7777
        ));
    }
    match elf_linkage(&resolved.data) {
        ElfLinkage::Static => {}
        ElfLinkage::NotElf => {
            out.errors.push(format!(
                "{label} is not an ELF binary: {path} (expected a static executable)"
            ));
        }
        ElfLinkage::Dynamic(interp) => {
            out.errors.push(format!(
                "{label} is dynamically linked (interpreter {interp}): {path} — a bare initramfs has no loader, build it static (musl with -C target-feature=+crt-static, or BusyBox with CONFIG_STATIC=y)"
            ));
        }
    }
}

/// Validate archive entries: the same checks
/// [`validate_rootfs`] runs, on already-parsed entries.
pub fn validate_entries(entries: &[CpioEntry]) -> Validation {
    let mut out = Validation::default();
    check_executable(entries, "init", "/init (rust-init)", &mut out);
    check_executable(entries, "bin/sh", "/bin/sh (BusyBox)", &mut out);
    for (path, consequence) in EXPECTED_BINARIES {
        if resolve(entries, path).is_none() {
            out.warnings
                .push(format!("{path} is not in the initramfs — {consequence}"));
        }
    }
    if resolve(entries, "etc/rust-init/services.toml").is_none() {
        out.warnings.push(
            "etc/rust-init/services.toml is not in the initramfs — rust-init will fall back to its built-in seat-manager + compositor services"
                .to_string(),
        );
    }
    for dir in ["proc", "sys", "dev", "tmp"] {
        if resolve(entries, dir).is_none() {
            out.warnings.push(format!(
                "{dir}/ is not in the initramfs — rust-init creates the mount point at boot, so this is only a warning"
            ));
        }
    }
    out
}

/// Validate a rootfs directory by collecting it and running
/// [`validate_entries`] on the result.
pub fn validate_rootfs(root: &Path) -> io::Result<Validation> {
    let entries = collect_rootfs(root)?;
    Ok(validate_entries(&entries))
}

/// The rootfs layout `rust-initramfs` expects, for the README
/// and for `--help`: path, what it is, and whether it is
/// required. Kept in code so the docs and the validator cannot
/// drift apart silently.
pub fn expected_layout() -> Vec<(&'static str, &'static str, bool)> {
    vec![
        ("init", "symlink to bin/rust-init (PID 1)", true),
        ("bin/rust-init", "rust-init, static musl build", true),
        ("bin/busybox", "BusyBox, static build", true),
        ("bin/sh", "symlink to busybox (the terminal's shell)", true),
        ("bin/initctl", "initctl client (optional)", false),
        ("bin/rust-seat", "seat daemon", false),
        ("bin/rust-compositor", "Wayland compositor", false),
        ("bin/rust-shell", "Wayland launcher", false),
        ("bin/rust-terminal", "Wayland terminal", false),
        ("bin/rust-services", "capability gate daemon", false),
        (
            "bin/rust-shell-host",
            "desktop host + provision one-shot",
            false,
        ),
        ("bin/tok-ui-runtime", "tok-ui shell runtime", false),
        (
            "etc/rust-shell-host/host.toml",
            "shell-host desktop config",
            false,
        ),
        (
            "usr/share/tok-ui/shell/",
            "shell components (.tui/.js) + demo/ + prelude.js",
            false,
        ),
        (
            "etc/rust-init/services.toml",
            "service manifest (else built-in defaults)",
            false,
        ),
        (
            "proc/",
            "mount point (created by rust-init if missing)",
            false,
        ),
        (
            "sys/",
            "mount point (created by rust-init if missing)",
            false,
        ),
        (
            "dev/",
            "mount point (created by rust-init if missing)",
            false,
        ),
        (
            "tmp/",
            "mount point (created by rust-init if missing)",
            false,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A fresh temp dir for one test, removed afterwards.
    fn temp_root() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("rust-initramfs-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn remove(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    /// A minimal ELF64 little-endian executable: one PT_LOAD
    /// segment, plus a PT_INTERP segment when `dynamic`.
    fn fake_elf(dynamic: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 64];
        bytes[0..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2; // ELF64
        bytes[5] = 1; // little-endian
        bytes[6] = 1; // ELF version
                      // e_type = ET_EXEC (2), e_machine = EM_X86_64 (62)
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes()); // e_version
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        let phnum: u16 = if dynamic { 2 } else { 1 };
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        bytes[56..58].copy_from_slice(&phnum.to_le_bytes()); // e_phnum
                                                             // Program header 0: PT_LOAD.
        let mut phdr = vec![0u8; 56];
        phdr[0..4].copy_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&phdr);
        if dynamic {
            // Program header 1: PT_INTERP, pointing at the
            // interpreter string appended after the headers.
            let interp = b"/lib/ld-musl-x86_64.so.1\0";
            let interp_offset = 64 + 56 * 2;
            let mut phdr = vec![0u8; 56];
            phdr[0..4].copy_from_slice(&3u32.to_le_bytes());
            phdr[8..16].copy_from_slice(&(interp_offset as u64).to_le_bytes());
            phdr[32..40].copy_from_slice(&(interp.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&phdr);
            bytes.extend_from_slice(interp);
        }
        bytes
    }

    /// A rootfs with a static /init and a static BusyBox
    /// behind /bin/sh, plus the desktop binaries and manifest
    /// (as files, not ELFs — the validator only checks the
    /// two executables' linkage).
    fn good_rootfs() -> PathBuf {
        let root = temp_root();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("etc/rust-init")).unwrap();
        for dir in ["proc", "sys", "dev", "tmp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("bin/rust-init"), fake_elf(false)).unwrap();
        fs::write(root.join("bin/busybox"), fake_elf(false)).unwrap();
        for bin in [
            "rust-seat",
            "rust-services",
            "rust-shell-host",
            "tok-ui-runtime",
            "rust-compositor",
            "rust-shell",
            "rust-terminal",
        ] {
            fs::write(root.join("bin").join(bin), b"placeholder").unwrap();
        }
        fs::write(root.join("etc/rust-init/services.toml"), b"# services\n").unwrap();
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

    #[test]
    fn elf_linkage_static_dynamic_and_not_elf() {
        assert_eq!(elf_linkage(&fake_elf(false)), ElfLinkage::Static);
        assert_eq!(
            elf_linkage(&fake_elf(true)),
            ElfLinkage::Dynamic("/lib/ld-musl-x86_64.so.1".to_string())
        );
        assert_eq!(elf_linkage(b"not an elf"), ElfLinkage::NotElf);
        assert_eq!(elf_linkage(&[]), ElfLinkage::NotElf);
        assert_eq!(elf_linkage(b"\x7fELF"), ElfLinkage::NotElf);
    }

    #[test]
    fn elf_linkage_real_host_binary_is_dynamic() {
        // The test binary itself is dynamically linked on a
        // normal host — a useful negative control: the check
        // must not call everything static.
        let exe = std::env::current_exe().unwrap();
        let bytes = fs::read(exe).unwrap();
        assert!(matches!(elf_linkage(&bytes), ElfLinkage::Dynamic(_)));
    }

    #[test]
    fn cpio_round_trip_with_padding_edges() {
        let entries = vec![
            CpioEntry::dir("bin", 0o755),
            CpioEntry::file("bin/sh", 0o755, vec![b'x'; 511]),
            CpioEntry::file("bin/empty", 0o644, Vec::new()),
            CpioEntry::file("bin/exact", 0o644, vec![b'y'; 512]),
            CpioEntry::file("bin/over", 0o644, vec![b'z'; 513]),
            CpioEntry::symlink("init", "bin/sh"),
        ];
        let mut bytes = Vec::new();
        write_cpio(&entries, &mut bytes).unwrap();
        assert_eq!(bytes.len() % 512, 0, "archive is 512-byte padded");
        let parsed = parse_cpio(&bytes).unwrap();
        assert_eq!(parsed, entries);
    }

    #[test]
    fn cpio_is_deterministic() {
        let root = good_rootfs();
        let a = build_archive(&root).unwrap();
        let b = build_archive(&root).unwrap();
        assert_eq!(a, b);
        remove(&root);
    }

    #[test]
    fn cpio_parser_rejects_bad_archives() {
        assert!(parse_cpio(b"070702garbage").is_err());
        assert!(parse_cpio(b"").is_err());
        // A valid entry but no trailer.
        let mut bytes = Vec::new();
        let entry = CpioEntry::file("init", 0o755, b"hi".to_vec());
        write_entry(&entry, 1, &mut bytes).unwrap();
        assert!(parse_cpio(&bytes).is_err());
        // A truncated archive.
        let root = good_rootfs();
        let full = build_archive(&root).unwrap();
        assert!(parse_cpio(&full[..full.len() / 2]).is_err());
        remove(&root);
    }

    #[test]
    fn validate_good_rootfs_is_ok() {
        let root = good_rootfs();
        let v = validate_rootfs(&root).unwrap();
        assert!(
            v.is_ok(),
            "errors: {:?}, warnings: {:?}",
            v.errors,
            v.warnings
        );
        assert!(v.warnings.is_empty(), "warnings: {:?}", v.warnings);
        remove(&root);
    }

    #[test]
    fn validate_missing_shell_is_an_error() {
        let root = good_rootfs();
        fs::remove_file(root.join("bin/sh")).unwrap();
        let v = validate_rootfs(&root).unwrap();
        assert!(!v.is_ok());
        assert!(v.errors.iter().any(|e| e.contains("/bin/sh")));
        remove(&root);
    }

    #[test]
    fn validate_missing_init_is_an_error() {
        let root = good_rootfs();
        fs::remove_file(root.join("init")).unwrap();
        let v = validate_rootfs(&root).unwrap();
        assert!(!v.is_ok());
        assert!(v.errors.iter().any(|e| e.contains("/init")));
        remove(&root);
    }

    #[test]
    fn validate_dynamic_shell_is_an_error_naming_the_interpreter() {
        let root = good_rootfs();
        // Replace the static BusyBox with a dynamic ELF.
        fs::write(root.join("bin/busybox"), fake_elf(true)).unwrap();
        let v = validate_rootfs(&root).unwrap();
        assert!(!v.is_ok());
        assert!(
            v.errors
                .iter()
                .any(|e| e.contains("/bin/sh") && e.contains("ld-musl")),
            "errors: {:?}",
            v.errors
        );
        remove(&root);
    }

    #[test]
    fn validate_non_elf_shell_is_an_error() {
        let root = good_rootfs();
        fs::write(root.join("bin/busybox"), b"#!/bin/sh\n").unwrap();
        let v = validate_rootfs(&root).unwrap();
        assert!(!v.is_ok());
        assert!(v.errors.iter().any(|e| e.contains("/bin/sh")));
        remove(&root);
    }

    #[test]
    fn validate_missing_desktop_binaries_are_warnings_not_errors() {
        let root = good_rootfs();
        fs::remove_file(root.join("bin/rust-terminal")).unwrap();
        fs::remove_file(root.join("etc/rust-init/services.toml")).unwrap();
        let v = validate_rootfs(&root).unwrap();
        assert!(v.is_ok(), "errors: {:?}", v.errors);
        assert_eq!(v.warnings.len(), 2);
        assert!(v.warnings.iter().any(|w| w.contains("rust-terminal")));
        assert!(v.warnings.iter().any(|w| w.contains("services.toml")));
        remove(&root);
    }

    #[test]
    fn validate_dangling_init_symlink_is_an_error() {
        let root = temp_root();
        fs::create_dir_all(root.join("bin")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("bin/no-such-binary", root.join("init")).unwrap();
        let v = validate_rootfs(&root).unwrap();
        assert!(!v.is_ok());
        assert!(v.errors.iter().any(|e| e.contains("dangling")));
        remove(&root);
    }

    #[test]
    fn collect_skips_keep_files() {
        let root = temp_root();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("empty/.keep"), b"").unwrap();
        let entries = collect_rootfs(&root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "empty");
        remove(&root);
    }
}
