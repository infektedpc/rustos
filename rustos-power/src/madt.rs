//! Multiple APIC Description Table (MADT, signature `"APIC"`).
//!
//! Layout: the 36-byte SDT header, a 32-bit local APIC address at
//! offset 36, 32-bit flags at offset 40, then a variable-length list
//! of interrupt-controller entries starting at offset 44. Each
//! entry starts with a 1-byte type and a 1-byte length.
//!
//! Entries this crate decodes:
//!
//! * Type 0 — Processor Local APIC (8 bytes): ACPI processor UID,
//!   APIC ID, flags (bit 0 = processor enabled).
//! * Type 1 — I/O APIC (12 bytes): I/O APIC ID, I/O APIC address,
//!   global system interrupt base.
//!
//! Any other entry type is yielded as [`MadtEntry::Unknown`] with
//! its type and length, so the iterator can skip over entries this
//! crate does not understand (local APIC NMI, address overrides,
//! …) without failing the whole table.
//!
//! The MADT is where the *real* APIC bases live: [`Madt::apic_bases`]
//! returns them as an [`ApicBases`], which the kernel hands to
//! `rustos-interrupts` instead of its hardcoded `0xFEE00000` /
//! `0xFEC00000` defaults.

use crate::error::AcpiError;
use crate::tables::{parse_sdt, read_u32, SdtHeader};

/// Offset of the first MADT entry (after the header + LAPIC
/// address + flags).
pub const MADT_ENTRIES_OFFSET: usize = 44;

/// MADT flags bit 0: the system has a dual 8259 PIC that must be
/// masked when the APICs take over (PCAT_COMPAT).
pub const MADT_FLAG_PCAT_COMPAT: u32 = 1 << 0;

/// Default local APIC base address — the reset value from the
/// IA32_APIC_BASE MSR, used when the MADT is unavailable. Kept in
/// sync with `rustos-interrupts::apic::LAPIC_BASE`.
pub const DEFAULT_LAPIC_BASE: u64 = 0xFEE0_0000;

/// Default I/O APIC base address. Kept in sync with
/// `rustos-interrupts::apic::IOAPIC_BASE`.
pub const DEFAULT_IOAPIC_BASE: u64 = 0xFEC0_0000;

/// One MADT entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MadtEntry {
    /// Type 0: processor local APIC.
    LocalApic {
        /// ACPI processor UID.
        processor_uid: u8,
        /// The processor's local APIC ID.
        apic_id: u8,
        /// Bit 0 set = this processor is enabled.
        flags: u32,
    },
    /// Type 1: I/O APIC.
    IoApic {
        /// I/O APIC ID.
        ioapic_id: u8,
        /// Memory-mapped base address of the I/O APIC.
        address: u32,
        /// Global system interrupt number of the first input.
        gsi_base: u32,
    },
    /// Any entry type this crate does not decode, with its type
    /// and length so the caller can still skip over it.
    Unknown {
        /// Entry type byte.
        entry_type: u8,
        /// Entry length byte.
        length: u8,
    },
}

/// The real APIC bases, discovered from the MADT.
///
/// `rustos-interrupts` hardcodes `LAPIC_BASE = 0xFEE00000` and
/// `IOAPIC_BASE = 0xFEC00000`; on hardware where the firmware put
/// the APICs elsewhere, the kernel must replace those defaults with
/// the values from [`Madt::apic_bases`] before constructing its
/// `LocalApic` / `IoApic` windows — e.g. `LocalApic::new(
/// VolatileRegWindow::new(bases.lapic as usize))` and
/// `IoApic::new(VolatileRegWindow::new(bases.ioapic_or_default()
/// as usize))`.
///
/// ```rust
/// use rustos_power::ApicBases;
/// let bases = ApicBases::defaults();
/// assert_eq!(bases.lapic, 0xFEE0_0000);
/// assert_eq!(bases.ioapic_or_default(), 0xFEC0_0000);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApicBases {
    /// Local APIC base address (from the MADT header, or the
    /// default `0xFEE00000` when the MADT is unavailable).
    pub lapic: u64,
    /// First I/O APIC base address from the MADT, or `None` when
    /// the MADT lists no I/O APIC.
    pub ioapic: Option<u64>,
}

impl ApicBases {
    /// The hardcoded defaults (`0xFEE00000` / `0xFEC00000`) —
    /// what `rustos-interrupts` uses when no MADT is available.
    pub fn defaults() -> Self {
        Self {
            lapic: DEFAULT_LAPIC_BASE,
            ioapic: Some(DEFAULT_IOAPIC_BASE),
        }
    }

    /// The I/O APIC base, falling back to the default `0xFEC00000`
    /// when the MADT listed no I/O APIC.
    pub fn ioapic_or_default(&self) -> u64 {
        self.ioapic.unwrap_or(DEFAULT_IOAPIC_BASE)
    }
}

/// The Multiple APIC Description Table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Madt<'a> {
    bytes: &'a [u8],
    /// Parsed header (length already validated against the buffer).
    pub header: SdtHeader,
    /// Local APIC base address (offset 36).
    pub local_apic_address: u32,
    /// MADT flags (offset 40); bit 0 = PCAT_COMPAT.
    pub flags: u32,
}

impl<'a> Madt<'a> {
    /// Parse and validate a MADT buffer (signature `"APIC"`).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, AcpiError> {
        let header = parse_sdt(bytes, b"APIC")?;
        if (header.length as usize) < MADT_ENTRIES_OFFSET {
            return Err(AcpiError::BadLength);
        }
        Ok(Self {
            bytes,
            header,
            local_apic_address: read_u32(bytes, 36).unwrap_or(0),
            flags: read_u32(bytes, 40).unwrap_or(0),
        })
    }

    /// True when the PCAT_COMPAT flag is set: a dual 8259 PIC is
    /// present and must be masked when the APICs take over.
    pub fn pcat_compat(&self) -> bool {
        self.flags & MADT_FLAG_PCAT_COMPAT != 0
    }

    /// Iterate over the MADT entries. Each item is `Ok(entry)` or
    /// `Err(AcpiError::BadEntryLength)` when an entry's length is
    /// impossible; iteration stops at the first error or at the
    /// end of the table.
    pub fn entries(&self) -> MadtEntryIter<'_> {
        MadtEntryIter {
            bytes: &self.bytes[..self.header.length as usize],
            offset: MADT_ENTRIES_OFFSET,
            errored: false,
        }
    }

    /// The first I/O APIC entry, or [`AcpiError::EntryNotFound`]
    /// when the MADT lists no I/O APIC.
    pub fn first_ioapic(&self) -> Result<MadtEntry, AcpiError> {
        for entry in self.entries() {
            let entry = entry?;
            if matches!(entry, MadtEntry::IoApic { .. }) {
                return Ok(entry);
            }
        }
        Err(AcpiError::EntryNotFound)
    }

    /// The real APIC bases from this MADT: the local APIC address
    /// from the header, and the first I/O APIC entry's address (or
    /// `None` when the MADT lists no I/O APIC). Hand the result to
    /// `rustos-interrupts` instead of its hardcoded defaults.
    pub fn apic_bases(&self) -> ApicBases {
        let ioapic = match self.first_ioapic() {
            Ok(MadtEntry::IoApic { address, .. }) => Some(address as u64),
            _ => None,
        };
        ApicBases {
            lapic: self.local_apic_address as u64,
            ioapic,
        }
    }
}

/// Iterator over MADT entries. See [`Madt::entries`].
pub struct MadtEntryIter<'a> {
    bytes: &'a [u8],
    offset: usize,
    errored: bool,
}

impl<'a> Iterator for MadtEntryIter<'a> {
    type Item = Result<MadtEntry, AcpiError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.errored || self.offset >= self.bytes.len() {
            return None;
        }
        let entry_type = self.bytes[self.offset];
        let length = self.bytes[self.offset + 1] as usize;
        if length < 2 || self.offset + length > self.bytes.len() {
            self.errored = true;
            return Some(Err(AcpiError::BadEntryLength));
        }
        let body = &self.bytes[self.offset..self.offset + length];
        let entry = match entry_type {
            0 if length >= 8 => MadtEntry::LocalApic {
                processor_uid: body[2],
                apic_id: body[3],
                flags: read_u32(body, 4).unwrap_or(0),
            },
            1 if length >= 12 => MadtEntry::IoApic {
                ioapic_id: body[2],
                address: read_u32(body, 4).unwrap_or(0),
                gsi_base: read_u32(body, 8).unwrap_or(0),
            },
            _ => MadtEntry::Unknown {
                entry_type,
                length: length as u8,
            },
        };
        self.offset += length;
        Some(Ok(entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tables;

    fn two_cpu_one_ioapic() -> Vec<u8> {
        test_tables::build_madt(
            0xFEE0_0000,
            &[
                test_tables::madt_local_apic(0, 0, 1),
                test_tables::madt_local_apic(1, 1, 1),
                test_tables::madt_ioapic(2, 0xFEC0_0000, 0),
            ],
        )
    }

    #[test]
    fn madt_parses_header_fields() {
        let table = two_cpu_one_ioapic();
        let madt = Madt::parse(&table).unwrap();
        assert_eq!(madt.local_apic_address, 0xFEE0_0000);
        assert_eq!(madt.flags, 1); // builder sets PCAT_COMPAT
        assert!(madt.pcat_compat());
    }

    #[test]
    fn madt_entries_decode_local_apic_and_ioapic() {
        let table = two_cpu_one_ioapic();
        let madt = Madt::parse(&table).unwrap();
        let entries: Vec<_> = madt.entries().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            entries[0],
            MadtEntry::LocalApic {
                processor_uid: 0,
                apic_id: 0,
                flags: 1,
            }
        );
        assert_eq!(
            entries[1],
            MadtEntry::LocalApic {
                processor_uid: 1,
                apic_id: 1,
                flags: 1,
            }
        );
        assert_eq!(
            entries[2],
            MadtEntry::IoApic {
                ioapic_id: 2,
                address: 0xFEC0_0000,
                gsi_base: 0,
            }
        );
    }

    #[test]
    fn madt_nonstandard_bases_come_through() {
        // Firmware that put the APICs somewhere unusual: the whole
        // point of this crate is that these values reach the kernel.
        let table =
            test_tables::build_madt(0xFEE8_0000, &[test_tables::madt_ioapic(0, 0xFEC8_0000, 0)]);
        let madt = Madt::parse(&table).unwrap();
        let bases = madt.apic_bases();
        assert_eq!(bases.lapic, 0xFEE8_0000);
        assert_eq!(bases.ioapic, Some(0xFEC8_0000));
        assert_eq!(bases.ioapic_or_default(), 0xFEC8_0000);
    }

    #[test]
    fn madt_apic_bases_defaults_when_no_ioapic() {
        let table = test_tables::build_madt(0xFEE0_0000, &[test_tables::madt_local_apic(0, 0, 1)]);
        let madt = Madt::parse(&table).unwrap();
        let bases = madt.apic_bases();
        assert_eq!(bases.lapic, 0xFEE0_0000);
        assert_eq!(bases.ioapic, None);
        assert_eq!(bases.ioapic_or_default(), DEFAULT_IOAPIC_BASE);
        assert_eq!(madt.first_ioapic(), Err(AcpiError::EntryNotFound));
    }

    #[test]
    fn apic_bases_defaults_match_interrupts_crate() {
        let bases = ApicBases::defaults();
        assert_eq!(bases.lapic, 0xFEE0_0000);
        assert_eq!(bases.ioapic, Some(0xFEC0_0000));
    }

    #[test]
    fn madt_unknown_entry_types_are_skipped() {
        // Type 2 (I/O APIC interrupt source override, 10 bytes)
        // sits between a local APIC and an I/O APIC; the iterator
        // yields it as Unknown and keeps going.
        let table = test_tables::build_madt(
            0xFEE0_0000,
            &[
                test_tables::madt_local_apic(0, 0, 1),
                vec![2u8, 10, 0, 0, 0, 0, 0, 0, 0, 0],
                test_tables::madt_ioapic(2, 0xFEC0_0000, 0),
            ],
        );
        let madt = Madt::parse(&table).unwrap();
        let decoded: Vec<_> = madt.entries().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(
            decoded[1],
            MadtEntry::Unknown {
                entry_type: 2,
                length: 10
            }
        );
        assert!(matches!(decoded[2], MadtEntry::IoApic { .. }));
    }

    #[test]
    fn madt_rejects_bad_signature() {
        let table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        assert_eq!(Madt::parse(&table), Err(AcpiError::BadSignature));
    }

    #[test]
    fn madt_rejects_bad_checksum() {
        let mut table = two_cpu_one_ioapic();
        table[44] ^= 0x01;
        assert_eq!(Madt::parse(&table), Err(AcpiError::BadChecksum));
    }

    #[test]
    fn madt_entry_with_impossible_length_errors() {
        // An entry claiming length 1 (shorter than its own
        // type/length prefix) stops the iterator with an error.
        let mut body = test_tables::madt_local_apic(0, 0, 1);
        body[1] = 1;
        let table = test_tables::build_madt(0xFEE0_0000, &[body]);
        let madt = Madt::parse(&table).unwrap();
        let mut iter = madt.entries();
        assert_eq!(iter.next(), Some(Err(AcpiError::BadEntryLength)));
        assert_eq!(iter.next(), None);
    }

    #[test]
    fn madt_entry_overrunning_table_errors() {
        // An entry claiming length 200 in a table with 8 bytes left.
        let body = vec![0u8, 200, 0, 0, 1, 0, 0, 0];
        let table = test_tables::build_madt(0xFEE0_0000, &[body]);
        let madt = Madt::parse(&table).unwrap();
        let mut iter = madt.entries();
        assert_eq!(iter.next(), Some(Err(AcpiError::BadEntryLength)));
    }

    #[test]
    fn madt_with_no_entries_parses() {
        let table = test_tables::build_madt(0xFEE0_0000, &[]);
        let madt = Madt::parse(&table).unwrap();
        assert_eq!(madt.entries().count(), 0);
        assert_eq!(madt.apic_bases().ioapic, None);
    }
}
