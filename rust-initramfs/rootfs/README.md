# rootfs skeleton

This directory holds the files `scripts/new-rootfs.sh`
copies into a fresh initramfs rootfs: the desktop service
manifest `etc/rust-init/services.toml` (tok-ui shell session;
the Wayland launcher stack is `services-launcher.toml` beside
it) and `etc/rust-shell-host/host.toml`. Shell components are
copied from the tok-ui checkout by new-rootfs.sh's second
argument into `usr/share/tok-ui/`. No token or rust-services
config lives here: the `provision` one-shot generates them
into /run at boot.

The binaries are deliberately **not** here: they are built
on the target machine (static musl builds of `rust-init`,
`rust-seat`, `rust-services`, `rust-shell-host`,
`tok-ui-runtime`, and a static BusyBox — see the crate
README and `scripts/fetch-busybox.sh`), then copied into
the rootfs's `bin/`. The skeleton script creates the
`init` and `bin/sh` symlinks and the empty mount-point
directories.

Empty directories do not survive in git, so the skeleton
script creates `proc/`, `sys/`, `dev/`, `tmp/`, and `run/`
itself instead of shipping them here.
