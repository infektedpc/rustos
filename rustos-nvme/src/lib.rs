//! `rustos-nvme` — NVMe storage driver for RustOS.
//!
//! * `registers` — controller register map, capability parsing, MMIO
//!   trait + mock.
//! * `queue` — submission/completion queue rings (64-byte SQ entries,
//!   16-byte CQ entries, phase bit) and doorbells.
//! * `commands` — admin + I/O command builders and Identify data
//!   parsing.
//! * `block` — the `BlockDevice` trait: what a filesystem (e.g.
//!   `rustos-fs` / `rustos-storage`) consumes, no matter which storage
//!   device is underneath.
//! * `driver` — `NvmeDriver`: the init sequence, namespace discovery,
//!   and block reads/writes over a `NvmeBackend`.
//!
//! The crate is `#![no_std]` outside tests so it can link into a
//! kernel. Tests run on the host with std, against mock MMIO and a
//! mock backend (no real NVMe hardware, no QEMU on this machine).
//!
//! # The `rustos-storage` seam
//!
//! `rustos-storage` is being built in parallel and does not exist yet
//! in this tree. This crate therefore defines its own `BlockDevice`
//! trait in `block.rs` — the contract `rustos-storage` is expected to
//! consume (a 512/4096-byte block device with `read_blocks` /
//! `write_blocks` / `flush`). When `rustos-storage` lands, it should
//! use this trait as-is, or this trait should be moved there and
//! re-exported here; the method names and semantics are documented on
//! the trait itself so either side can adapt without breaking callers.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod block;
pub mod commands;
pub mod driver;
pub mod queue;
pub mod registers;

pub use block::BlockDevice;
pub use commands::{IdentifyController, IdentifyNamespace, LbaFormat};
pub use driver::{Dma, IdentityDma, NamespaceInfo, NvmeBackend, NvmeDriver};
pub use queue::{Completion, CompletionQueue, QueuePair, SubmissionQueue};
pub use registers::{Capabilities, ControllerRegs, Mmio, MockMmio};

use core::fmt;

/// PCI class/subclass/prog-if for an NVMe controller (PCI class 01h,
/// subclass 08h, programming interface 02h — NVM Express).
pub const PCI_CLASS_MASS_STORAGE: u8 = 0x01;
pub const PCI_SUBCLASS_NVME: u8 = 0x08;
pub const PCI_PROGIF_NVME: u8 = 0x02;

/// True when a PCI device's class codes identify it as an NVMe
/// controller. Same convention as `rustos-nic::probe` (vendor/device
/// IDs there, class codes here — NVMe is identified by class).
pub fn is_nvme_device(class: u8, subclass: u8, prog_if: u8) -> bool {
    class == PCI_CLASS_MASS_STORAGE
        && subclass == PCI_SUBCLASS_NVME
        && prog_if == PCI_PROGIF_NVME
}

/// Errors from the NVMe driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmeError {
    /// A command did not complete within the poll budget.
    Timeout,
    /// The controller completed a command with an error status.
    /// `sc` is the 8-bit status code, `sct` the 3-bit status-code type.
    CommandFailed { sc: u8, sct: u8 },
    /// A submission queue was full when a command was submitted.
    QueueFull,
    /// No namespace was discovered (or the requested one does not exist).
    NoNamespace,
    /// Identify data was too short or internally inconsistent.
    BadIdentify,
    /// The driver was used in the wrong state (e.g. I/O before init).
    InvalidState,
    /// A caller argument was invalid (e.g. a buffer that is not a
    /// whole number of blocks).
    InvalidArgument,
    /// The hardware or command is not supported by this driver.
    Unsupported,
}

impl fmt::Display for NvmeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NvmeError::Timeout => write!(f, "NVMe command timed out"),
            NvmeError::CommandFailed { sc, sct } => {
                write!(f, "NVMe command failed: status code {sc:#x} type {sct}")
            }
            NvmeError::QueueFull => write!(f, "NVMe submission queue full"),
            NvmeError::NoNamespace => write!(f, "NVMe: no namespace found"),
            NvmeError::BadIdentify => write!(f, "NVMe: bad Identify data"),
            NvmeError::InvalidState => write!(f, "NVMe: driver in wrong state"),
            NvmeError::InvalidArgument => write!(f, "NVMe: invalid argument"),
            NvmeError::Unsupported => write!(f, "NVMe: unsupported"),
        }
    }
}

impl core::error::Error for NvmeError {}
