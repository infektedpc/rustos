//! ACPI errors shared by every module in this crate.

use core::fmt;

/// Every failure this crate can report. All variants are plain data
/// (no allocation, no `std`), so the error type is usable from a
/// `no_std` kernel as well as from host tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiError {
    /// The byte buffer is smaller than the minimum for the structure
    /// being parsed.
    TooShort,
    /// A table signature does not match the expected value
    /// (`"RSD PTR "`, `"FACP"`, `"APIC"`, …).
    BadSignature,
    /// The byte-sum checksum of a table is not 0 (mod 256).
    BadChecksum,
    /// A table's declared length is inconsistent with the buffer
    /// (shorter than its header, longer than the bytes supplied, or
    /// not a whole number of entries for RSDT/XSDT).
    BadLength,
    /// A sub-structure length is impossible (a MADT entry shorter
    /// than its 2-byte type/length prefix, or running past the end
    /// of its table).
    BadEntryLength,
    /// The requested entry is not in the table (e.g. no I/O APIC
    /// entry in the MADT).
    EntryNotFound,
    /// No `\_S5` object was found in the DSDT.
    S5NotFound,
    /// The `\_S5` package exists but does not decode as a package of
    /// integer sleep-type values.
    MalformedAml,
    /// An SLP_TYP value is outside the 3-bit range 0..=7.
    InvalidSlpTyp,
    /// The FADT has no usable PM1a control block (both the legacy
    /// and the X_ fields are zero or out of I/O-port range).
    NoPm1ControlBlock,
    /// `poweroff` / `sleep` was called without SLP_TYP values
    /// (no `\_S5` scan and no caller-supplied override).
    NoSlpTyp,
    /// The FADT has no usable reset register (reset-register address
    /// is zero, or the table is revision 1, which has none).
    NoResetRegister,
    /// A register lives in an address space this crate cannot write
    /// (anything other than system I/O or system memory).
    AddressSpaceUnsupported,
    /// An I/O-port address does not fit in 16 bits.
    AddressOutOfRange,
}

impl fmt::Display for AcpiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            AcpiError::TooShort => "buffer too short for the structure",
            AcpiError::BadSignature => "table signature mismatch",
            AcpiError::BadChecksum => "table checksum mismatch",
            AcpiError::BadLength => "table length inconsistent with buffer",
            AcpiError::BadEntryLength => "sub-table entry length is impossible",
            AcpiError::EntryNotFound => "entry not found in table",
            AcpiError::S5NotFound => "no \\_S5 object in the DSDT",
            AcpiError::MalformedAml => "\\_S5 package does not decode",
            AcpiError::InvalidSlpTyp => "SLP_TYP value outside 0..=7",
            AcpiError::NoPm1ControlBlock => "FADT has no usable PM1a control block",
            AcpiError::NoSlpTyp => "no SLP_TYP values available for this sleep state",
            AcpiError::NoResetRegister => "FADT has no usable reset register",
            AcpiError::AddressSpaceUnsupported => "register address space not supported",
            AcpiError::AddressOutOfRange => "I/O port address does not fit in 16 bits",
        };
        f.write_str(msg)
    }
}
