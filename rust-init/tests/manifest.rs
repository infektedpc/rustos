//! Manifest parsing + supervisor construction from a manifest.

use rust_init::manifest::{Manifest, RestartPolicy};
use rust_init::supervisor::Supervisor;

#[test]
fn manifest_builds_supervisor() {
    let text = r#"
        [[service]]
        name = "a"
        exec = "/bin/sleep"
        args = ["30"]
        restart = "Always"

        [[service]]
        name = "b"
        exec = "/bin/true"
    "#;
    let manifest = Manifest::from_toml(text).unwrap();
    let sup = Supervisor::from_manifest(&manifest);
    assert_eq!(sup.services.len(), 2);
    assert_eq!(sup.services[0].config.name, "a");
    assert_eq!(sup.services[0].config.args, vec!["30".to_string()]);
    assert_eq!(sup.services[0].config.restart, RestartPolicy::Always);
    // The second service used the default restart policy.
    assert_eq!(sup.services[1].config.restart, RestartPolicy::OnFailure);
}

#[test]
fn example_manifest_loads() {
    let manifest = Manifest::from_file("examples/services.toml").unwrap();
    assert_eq!(manifest.service.len(), 4);
    assert_eq!(manifest.service[0].name, "seat-manager");
    assert_eq!(manifest.service[0].exec, "rust-seat");
    assert_eq!(
        manifest.service[0].ready_socket.as_deref(),
        Some("/run/seat.sock")
    );
    assert_eq!(manifest.service[1].name, "compositor");
    assert_eq!(manifest.service[1].after, vec!["seat-manager".to_string()]);
    // The compositor asks the seat daemon for its fds — the
    // supervisor requests them over the seat socket at spawn time.
    assert_eq!(manifest.seat_socket.as_deref(), Some("/run/seat.sock"));
    // ...and `from_manifest` points the supervisor at that socket.
    let sup = Supervisor::from_manifest(&manifest);
    assert_eq!(sup.seat_socket_path, "/run/seat.sock");
    assert_eq!(
        manifest.service[1].capabilities,
        vec![
            rust_init::manifest::Capability::SeatAccess("gpu".to_string()),
            rust_init::manifest::Capability::SeatAccess("input0".to_string()),
        ]
    );
    // The launcher comes after the compositor: it needs the
    // compositor up before its Wayland socket exists.
    assert_eq!(manifest.service[2].name, "shell");
    assert_eq!(manifest.service[2].exec, "rust-shell");
    assert_eq!(manifest.service[2].after, vec!["compositor".to_string()]);
    // The terminal is the first real app: it runs a shell in a
    // pty, so it needs the compositor (and, in the guest, a
    // /bin/sh in the initramfs) before it can open a window.
    assert_eq!(manifest.service[3].name, "terminal");
    assert_eq!(manifest.service[3].exec, "rust-terminal");
    assert_eq!(manifest.service[3].after, vec!["compositor".to_string()]);
    assert_eq!(
        manifest.service[3].restart,
        rust_init::manifest::RestartPolicy::OnFailure
    );
}
