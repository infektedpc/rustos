//! Stage 0 mounts (spec Part 2, Stage 0; prototype §3a).
//!
//! PID 1 mounts the virtual filesystems `/proc`, `/sys`, `/dev` and
//! `/tmp` before anything else. A mount that fails is only a warning:
//! PID 1 must never die because one mount failed (spec Part 2: never
//! panic in PID 1 — log the error and keep going).

use rustix::fs::{mkdir, Mode};
use rustix::mount::{mount, MountFlags};

/// One virtual-filesystem mount.
pub struct MountSpec {
    pub source: &'static str,
    pub target: &'static str,
    pub fstype: &'static str,
    pub flags: MountFlags,
}

/// The Stage 0 mount table, exactly as in the spec prototype.
pub fn virtual_filesystem_mounts() -> [MountSpec; 4] {
    [
        MountSpec {
            source: "proc",
            target: "/proc",
            fstype: "proc",
            flags: MountFlags::NOSUID | MountFlags::NOEXEC | MountFlags::NODEV,
        },
        MountSpec {
            source: "sysfs",
            target: "/sys",
            fstype: "sysfs",
            flags: MountFlags::NOSUID | MountFlags::NOEXEC | MountFlags::NODEV,
        },
        MountSpec {
            source: "devtmpfs",
            target: "/dev",
            fstype: "devtmpfs",
            flags: MountFlags::NOSUID,
        },
        MountSpec {
            source: "tmpfs",
            target: "/tmp",
            fstype: "tmpfs",
            flags: MountFlags::NOSUID | MountFlags::NODEV,
        },
    ]
}

/// Mount every virtual filesystem in the table, creating the mount
/// point first. Failures are warnings, never fatal.
pub fn mount_virtual_filesystems() {
    for m in virtual_filesystem_mounts() {
        let _ = mkdir(m.target, Mode::from_bits_truncate(0o755));
        if let Err(e) = mount(m.source, m.target, m.fstype, m.flags, "") {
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
        assert_eq!(mounts.len(), 4);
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
    }

    // NOTE: there is deliberately no test that calls
    // `mount_virtual_filesystems()`. It mutates the mount namespace
    // of the test process (and as root it would stack mounts on
    // /proc, /sys, /dev, /tmp). The table above is the testable
    // part; the real mounts run only when this binary is PID 1.
}
