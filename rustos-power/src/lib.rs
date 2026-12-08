//! rustos-power — ACPI discovery and power control for a Rust OS.
//!
//! * `rsdp` — RSDP discovery: BIOS scan (EBDA + `0xE0000..0xFFFFF`)
//!   via [`Rsdp::parse_from`] / [`discover_rsdp`], or the UEFI
//!   handoff (the bootloader hands the RSDP address straight to
//!   [`Rsdp::parse_from`]).
//! * `tables` — the 36-byte SDT header, checksums, Generic Address
//!   Structures, and the RSDT / XSDT entry lists.
//! * `fadt` — the Fixed ACPI Description Table: legacy and X_
//!   register blocks (PM1a/b control blocks, reset register),
//!   revision-aware (rev 1 = 116 bytes, rev 2 = 244, rev 5+ = 276).
//! * `madt` — the Multiple APIC Description Table: local-APIC and
//!   I/O-APIC entries, and [`ApicBases`] — the real APIC bases the
//!   kernel hands to `rustos-interrupts` instead of its hardcoded
//!   `0xFEE00000` / `0xFEC00000` defaults.
//! * `aml` — a minimal AML scanner that finds the `\_S5` object in
//!   a DSDT and reads its SLP_TYP values (no AML interpreter).
//! * `power` — S-state poweroff / sleep / reboot through the FADT's
//!   PM1 control blocks and reset register, generic over [`PortIo`]
//!   (mocked in tests, real `out` instructions on x86_64).
//!
//! The crate is `#![no_std]` outside tests so it can link into a
//! kernel. Tests run on the host with std. No external crates.

#![cfg_attr(not(test), no_std)]

pub mod aml;
pub mod error;
pub mod fadt;
pub mod madt;
pub mod power;
pub mod rsdp;
pub mod tables;

#[cfg(test)]
mod test_tables;

pub use aml::{find_s5_slp_typ, SlpTyp};
pub use error::AcpiError;
pub use fadt::Fadt;
pub use madt::{ApicBases, Madt, MadtEntry};
#[cfg(target_arch = "x86_64")]
pub use power::RealPorts;
pub use power::{MockPorts, Pm1Control, PortIo, PowerControl};
pub use rsdp::{discover_rsdp, BiosMemory, Rsdp};
pub use tables::{GenericAddress, Rsdt, SdtHeader, Xsdt};
