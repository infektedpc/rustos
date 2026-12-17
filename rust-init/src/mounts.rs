//! Stage 0 mounts (spec Part 2, Stage 0; prototype §3a).
//!
//! PID 1 mounts the virtual filesystems `/proc`, `/sys`, `/dev`,
//! `/dev/pts` and `/tmp` before anything else. A mount that fails
//! is only a warning: PID 1 must never die because one mount failed
//! (spec Part 2: never panic in PID 1 — log the error and keep going).
//!
//! `/dev/pts` (devpts) must come after `/dev` in the table: its
//! mount point is created on the mounted devtmpfs, and without
//! devpts there are no pty slaves — `forkpty` fails with ENOENT
//! and the terminal cannot spawn a shell (seen on the 2026-12-09
//! QEMU boot: `[terminal] cannot spawn /bin/sh: forkpty: ENOENT`).

use rustix::fs::{mkdir, Mode};
use rustix::mount::{mount, MountFlags};

/// One virtual-filesystem mount.
pub struct MountSpec {
    pub source: &'static str,
    pub target: &'static str,
    pub fstype: &'static str,
    pub flags: MountFlags,
    /// Mount options (the `data` argument); empty for most mounts.
    pub data: &'static str,
}

/// The Stage 0 mount table, exactly as in the spec prototype.
pub fn virtual_filesystem_mounts() -> [MountSpec; 5] {
    [
        MountSpec {
            source: "proc",
            target: "/proc",
            fstype: "proc",
            flags: MountFlags::NOSUID | MountFlags::NOEXEC | MountFlags::NODEV,
            data: "",
        },
        MountSpec {
            source: "sysfs",
            target: "/sys",
            fstype: "sysfs",
            flags: MountFlags::NOSUID | MountFlags::NOEXEC | MountFlags::NODEV,
            data: "",
        },
        MountSpec {
            source: "devtmpfs",
            target: "/dev",
            fstype: "devtmpfs",
            flags: MountFlags::NOSUID,
            data: "",
        },
        MountSpec {
            source: "tmpfs",
            target: "/tmp",
            fstype: "tmpfs",
            flags: MountFlags::NOSUID | MountFlags::NODEV,
            data: "",
        },
        MountSpec {
            // devpts, after /dev: the pty slaves forkpty needs.
            // mode 620 / ptmxmode 666 are the usual devpts
            // defaults (root-only here, but standard).
            source: "devpts",
            target: "/dev/pts",
            fstype: "devpts",
            flags: MountFlags::NOSUID | MountFlags::NOEXEC,
            data: "mode=620,ptmxmode=666",
        },
    ]
}

/// Mount every virtual filesystem in the table, creating the mount
/// point first. Failures are warnings, never fatal.
pub fn mount_virtual_filesystems() {
    for m in virtual_filesystem_mounts() {
        let _ = mkdir(m.target, Mode::from_bits_truncate(0o755));
        if let Err(e) = mount(m.source, m.target, m.fstype, m.flags, m.data) {
            eprintln!("[init] Warning: failed to mount {}: {:?}", m.target, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_table_is_the_spec_table() {
        let mounts = virtual_filesystem_mounts();
        assert_eq!(mounts.len(), 5);
        assert_eq!(mounts[0].target, "/proc");
        assert_eq!(mounts[0].fstype, "proc");
        assert_eq!(mounts[1].target, "/sys");
        assert_eq!(mounts[1].fstype, "sysfs");
        assert_eq!(mounts[2].target, "/dev");
        assert_eq!(mounts[2].fstype, "devtmpfs");
        assert_eq!(mounts[3].target, "/tmp");
        assert_eq!(mounts[3].fstype, "tmpfs");
        // /proc and /sys are fully locked down; /dev and /tmp keep
        // their spec flags.
        assert!(mounts[0].flags.contains(MountFlags::NOEXEC));
        assert!(mounts[0].flags.contains(MountFlags::NODEV));
        assert!(!mounts[2].flags.contains(MountFlags::NOEXEC));
        assert!(mounts[3].flags.contains(MountFlags::NODEV));
        // devpts comes after /dev (its mount point lives on the
        // mounted devtmpfs) and is what makes forkpty work.
        assert_eq!(mounts[4].target, "/dev/pts");
        assert_eq!(mounts[4].fstype, "devpts");
        assert!(mounts[4].flags.contains(MountFlags::NOEXEC));
    }

    // NOTE: there is deliberately no test that calls
    // `mount_virtual_filesystems()`. It mutates the mount namespace
    // of the test process (and as root it would stack mounts on
    // /proc, /sys, /dev, /tmp). The table above is the testable
    // part; the real mounts run only when this binary is PID 1.
}
