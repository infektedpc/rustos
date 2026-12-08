//! rustos-usb — USB stack for a Rust OS.
//!
//! Layers, bottom to top:
//!
//! ```text
//!   HID keyboard/mouse        Mass Storage (BOT + SCSI)
//!              \                     /
//!               device enumeration (reset -> address -> configure)
//!                            |
//!              xHCI host controller (rings, slots, ports)
//!                            |
//!              PCI (xHCI function, class 0x0C/0x03/0x30)
//! ```
//!
//! The crate is `#![no_std]` outside tests (core + alloc only, zero
//! external crates) so it can link into a kernel. Every hardware
//! register is behind a trait (`Mmio`, `BulkTransport`, …) with an
//! in-memory mock, so the whole stack is unit-testable on the host.
//! IRQ note: an xHCI function is typically on a PIC IRQ (e.g. IRQ 11,
//! vector 43 after the remap in `rustos-interrupts`, PIC base 32),
//! or an MSI vector; see `rustos-nic` for the same PCI/IRQ pattern.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod descriptor;
pub mod enumeration;
pub mod hid;
pub mod mass_storage;
pub mod xhci;

pub use descriptor::{
    ClassCode, ConfigDescriptor, DeviceDescriptor, EndpointDescriptor, InterfaceDescriptor,
};
pub use enumeration::{DeviceTree, Enumerator, UsbDevice, UsbSpeed};
pub use hid::{HidParser, KeyboardReport, MouseReport};
pub use mass_storage::{BlockDevice, MassStorageDevice};
pub use xhci::{Mmio, Xhci};

/// Errors returned by the USB stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbError {
    /// Buffer shorter than the structure being parsed.
    TooShort,
    /// Bad magic / signature / length field.
    BadDescriptor,
    /// Descriptor type not recognised.
    UnknownDescriptor,
    /// No device at this address / port.
    NoDevice,
    /// The device is in the wrong state for this operation.
    InvalidState,
    /// A transfer timed out or was stalled.
    TransferFailed,
    /// A supplied buffer was too small.
    BufferTooSmall,
    /// The controller / slot / ring is full.
    QueueFull,
    /// The device reported an error (CSW status != 0, etc.).
    DeviceError(u8),
}

impl core::fmt::Display for UsbError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            UsbError::TooShort => "buffer too short",
            UsbError::BadDescriptor => "bad descriptor",
            UsbError::UnknownDescriptor => "unknown descriptor type",
            UsbError::NoDevice => "no such device",
            UsbError::InvalidState => "invalid state for this operation",
            UsbError::TransferFailed => "transfer failed",
            UsbError::BufferTooSmall => "buffer too small",
            UsbError::QueueFull => "queue full",
            UsbError::DeviceError(s) => return write!(f, "device error status {s}"),
        };
        write!(f, "{s}")
    }
}

/// PCI (class, subclass, prog-if) of an xHCI host controller.
pub const XHCI_PCI_CLASS: (u8, u8, u8) = (0x0C, 0x03, 0x30);

/// Which driver, if any, handles this PCI device (class triple).
pub const fn probe(class: u8, subclass: u8, prog_if: u8) -> bool {
    class == XHCI_PCI_CLASS.0 && subclass == XHCI_PCI_CLASS.1 && prog_if == XHCI_PCI_CLASS.2
}
