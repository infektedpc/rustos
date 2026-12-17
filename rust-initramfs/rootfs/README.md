# rootfs skeleton

This directory holds the files `scripts/new-rootfs.sh`
copies into a fresh initramfs rootfs — currently just the
service manifest, `etc/rust-init/services.toml` (copied
from `rust-init/examples/services.toml`).

The binaries are deliberately **not** here: they are built
on the target machine (static musl builds of `rust-init`,
`rust-seat`, `rust-compositor`, `rust-shell`,
`rust-terminal`, and a static BusyBox — see the crate
README and `scripts/fetch-busybox.sh`), then copied into
the rootfs's `bin/`. The skeleton script creates the
`init` and `bin/sh` symlinks and the empty mount-point
directories.

Empty directories do not survive in git, so the skeleton
script creates `proc/`, `sys/`, `dev/`, `tmp/`, and `run/`
itself instead of shipping them here.
