#![cfg_attr(not(test), no_std)]
extern crate alloc;

pub mod device;
pub mod e1000;
pub mod pci;
pub mod ports;
pub mod virtio;

pub use device::{MacAddress, MockNic, NetError, NetworkDevice};
pub use e1000::{E1000, Mmio};
pub use pci::{Bar, BarKind, PciAddress, PciConfig, PciDevice};
pub use ports::{MockPorts, PortIo};
/// `RealPorts` is x86_64-only (`in`/`out` instructions — see
/// `ports.rs`): the re-export is gated the same way, or the crate
/// fails to compile on any other target (riscv64 first hit it in
/// Phase 0 of the RISC-V port: E0432, `no RealPorts in ports`).
#[cfg(target_arch = "x86_64")]
pub use ports::RealPorts;
pub use virtio::{VirtioNet, Virtqueue};

/// A PCI device this crate has a driver for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverKind {
    E1000,
    VirtioNet,
}

/// Known (vendor, device, name) table. QEMU's default NIC is the
/// e1000 0x100E; virtio-net is what `-netdev user -device virtio-net-pci`
/// presents.
pub const SUPPORTED_DEVICES: &[(u16, u16, &str)] = &[
    (0x8086, 0x100E, "Intel 82540EM Gigabit Ethernet (e1000)"),
    (0x8086, 0x100F, "Intel 82545EM Gigabit Ethernet (e1000)"),
    (0x8086, 0x10D3, "Intel 82574L Gigabit Ethernet (e1000)"),
    (0x8086, 0x10C9, "Intel 82576 Gigabit Ethernet (e1000)"),
    (0x1AF4, 0x1000, "Virtio network device (legacy)"),
    (0x1AF4, 0x1041, "Virtio network device (modern)"),
];

/// Which driver, if any, handles this PCI device.
pub const fn probe(vendor: u16, device: u16) -> Option<DriverKind> {
    match (vendor, device) {
        (0x8086, 0x100E) | (0x8086, 0x100F) | (0x8086, 0x10D3) | (0x8086, 0x10C9) => {
            Some(DriverKind::E1000)
        }
        (0x1AF4, 0x1000) | (0x1AF4, 0x1041) => Some(DriverKind::VirtioNet),
        _ => None,
    }
}
