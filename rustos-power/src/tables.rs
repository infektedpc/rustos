//! Common ACPI table plumbing: the 36-byte SDT header, checksums,
//! Generic Address Structures, and the RSDT / XSDT entry lists.
//!
//! Everything here parses from byte slices — no hardware access —
//! so it is fully host-testable. A kernel maps the physical table
//! addresses (from the RSDP) and hands the bytes in.

use crate::error::AcpiError;

/// An ACPI table is valid when the sum of every byte in it, taken
/// modulo 256, is zero.
pub fn checksum_valid(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)) == 0
}

pub(crate) fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let b = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

pub(crate) fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let b = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

pub(crate) fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let b = bytes.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

// ---- SDT header -------------------------------------------------------

/// The 36-byte header every System Description Table carries
/// (all tables except the RSDP and FACS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdtHeader {
    /// 4-byte ASCII signature, e.g. `b"FACP"`, `b"APIC"`.
    pub signature: [u8; 4],
    /// Total table length in bytes, including this header.
    pub length: u32,
    /// Table revision (1 = ACPI 1.0, 2 = ACPI 2.0, …).
    pub revision: u8,
    /// Checksum byte (the whole table sums to 0 mod 256).
    pub checksum: u8,
    /// OEM identifier (6 ASCII bytes, not NUL-terminated).
    pub oem_id: [u8; 6],
    /// OEM table identifier (8 ASCII bytes).
    pub oem_table_id: [u8; 8],
    /// OEM revision of this table.
    pub oem_revision: u32,
    /// Creator identifier (4 ASCII bytes).
    pub creator_id: [u8; 4],
    /// Creator revision of this table.
    pub creator_revision: u32,
}

impl SdtHeader {
    /// Size of the header in bytes.
    pub const SIZE: usize = 36;

    /// Parse the header from the first 36 bytes of `bytes`.
    /// Does not check the signature, length or checksum — use
    /// [`SdtHeader::validate`] for that.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        if bytes.len() < Self::SIZE {
            return Err(AcpiError::TooShort);
        }
        Ok(Self {
            signature: [bytes[0], bytes[1], bytes[2], bytes[3]],
            length: read_u32(bytes, 4).ok_or(AcpiError::TooShort)?,
            revision: bytes[8],
            checksum: bytes[9],
            oem_id: [
                bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
            ],
            oem_table_id: [
                bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                bytes[23],
            ],
            oem_revision: read_u32(bytes, 24).ok_or(AcpiError::TooShort)?,
            creator_id: [bytes[28], bytes[29], bytes[30], bytes[31]],
            creator_revision: read_u32(bytes, 32).ok_or(AcpiError::TooShort)?,
        })
    }

    /// The signature as a 4-byte ASCII slice.
    pub fn signature_bytes(&self) -> &[u8; 4] {
        &self.signature
    }

    /// Validate a whole table buffer against this header: the
    /// declared length must fit the buffer (and cover the header),
    /// the signature must be `expected`, and the checksum over the
    /// declared length must be valid.
    pub fn validate(&self, bytes: &[u8], expected: &[u8; 4]) -> Result<(), AcpiError> {
        if &self.signature != expected {
            return Err(AcpiError::BadSignature);
        }
        let len = self.length as usize;
        if len < Self::SIZE || len > bytes.len() {
            return Err(AcpiError::BadLength);
        }
        if !checksum_valid(&bytes[..len]) {
            return Err(AcpiError::BadChecksum);
        }
        Ok(())
    }
}

/// Parse a table buffer: read its header and validate it against
/// `expected` (signature, length, checksum). Returns the header;
/// the caller keeps the buffer for the table body.
pub fn parse_sdt(bytes: &[u8], expected: &[u8; 4]) -> Result<SdtHeader, AcpiError> {
    let header = SdtHeader::parse(bytes)?;
    header.validate(bytes, expected)?;
    Ok(header)
}

// ---- Generic Address Structure ----------------------------------------

/// A Generic Address Structure (ACPI spec §5.2.3.2): 12 bytes
/// describing where a register lives and how wide it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GenericAddress {
    /// Address space: 0 = system memory, 1 = system I/O, 2 = PCI
    /// config space, 3 = embedded controller, … (see [`GenericAddress::SYSTEM_MEMORY`]
    /// / [`GenericAddress::SYSTEM_IO`]).
    pub address_space: u8,
    /// Register width in bits.
    pub bit_width: u8,
    /// Bit offset within the register.
    pub bit_offset: u8,
    /// Access size: 0 = undefined, 1 = byte, 2 = word, 3 = dword,
    /// 4 = qword.
    pub access_size: u8,
    /// Address in its address space.
    pub address: u64,
}

impl GenericAddress {
    /// System memory address space.
    pub const SYSTEM_MEMORY: u8 = 0;
    /// System I/O (port) address space.
    pub const SYSTEM_IO: u8 = 1;

    /// Size of the structure in bytes.
    pub const SIZE: usize = 12;

    /// Parse a GAS from 12 bytes starting at `offset`.
    /// Returns a zeroed GAS when the bytes are not present (the
    /// caller uses this for optional X_ fields in a short FADT).
    pub fn parse_or_zero(bytes: &[u8], offset: usize) -> Self {
        let Some(b) = bytes.get(offset..offset + Self::SIZE) else {
            return Self::default();
        };
        Self {
            address_space: b[0],
            bit_width: b[1],
            bit_offset: b[2],
            access_size: b[3],
            address: u64::from_le_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]]),
        }
    }

    /// True when the address is non-zero (the register exists).
    pub fn is_present(&self) -> bool {
        self.address != 0
    }

    /// True when the register lives in system I/O space.
    pub fn is_io(&self) -> bool {
        self.address_space == Self::SYSTEM_IO
    }

    /// True when the register lives in system memory space.
    pub fn is_memory(&self) -> bool {
        self.address_space == Self::SYSTEM_MEMORY
    }

    /// The address as a 16-bit I/O port, or `None` when it is not an
    /// I/O-space register or does not fit in 16 bits.
    pub fn as_io_port(&self) -> Option<u16> {
        if !self.is_io() || self.address > u16::MAX as u64 {
            return None;
        }
        Some(self.address as u16)
    }
}

// ---- RSDT / XSDT ------------------------------------------------------

/// Root System Description Table: the SDT header followed by an
/// array of 32-bit physical addresses of other SDTs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rsdt<'a> {
    bytes: &'a [u8],
    /// Parsed header (length already validated against the buffer).
    pub header: SdtHeader,
}

impl<'a> Rsdt<'a> {
    /// Parse and validate an RSDT buffer (signature `"RSDT"`).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, AcpiError> {
        let header = parse_sdt(bytes, b"RSDT")?;
        if !(header.length as usize - SdtHeader::SIZE).is_multiple_of(4) {
            return Err(AcpiError::BadLength);
        }
        Ok(Self { bytes, header })
    }

    /// Number of table addresses in the RSDT.
    pub fn entry_count(&self) -> usize {
        (self.header.length as usize - SdtHeader::SIZE) / 4
    }

    /// The `i`-th table address (`None` when `i` is out of range).
    pub fn entry(&self, i: usize) -> Option<u32> {
        if i >= self.entry_count() {
            return None;
        }
        read_u32(self.bytes, SdtHeader::SIZE + i * 4)
    }

    /// All table addresses, in table order.
    pub fn entries(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.entry_count()).filter_map(|i| self.entry(i))
    }
}

/// Extended System Description Table: the SDT header followed by an
/// array of 64-bit physical addresses of other SDTs. Used when the
/// RSDP is revision 2+ (ACPI 2.0 and later); prefer it over the RSDT
/// whenever it is present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Xsdt<'a> {
    bytes: &'a [u8],
    /// Parsed header (length already validated against the buffer).
    pub header: SdtHeader,
}

impl<'a> Xsdt<'a> {
    /// Parse and validate an XSDT buffer (signature `"XSDT"`).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, AcpiError> {
        let header = parse_sdt(bytes, b"XSDT")?;
        if !(header.length as usize - SdtHeader::SIZE).is_multiple_of(8) {
            return Err(AcpiError::BadLength);
        }
        Ok(Self { bytes, header })
    }

    /// Number of table addresses in the XSDT.
    pub fn entry_count(&self) -> usize {
        (self.header.length as usize - SdtHeader::SIZE) / 8
    }

    /// The `i`-th table address (`None` when `i` is out of range).
    pub fn entry(&self, i: usize) -> Option<u64> {
        if i >= self.entry_count() {
            return None;
        }
        read_u64(self.bytes, SdtHeader::SIZE + i * 8)
    }

    /// All table addresses, in table order.
    pub fn entries(&self) -> impl Iterator<Item = u64> + '_ {
        (0..self.entry_count()).filter_map(|i| self.entry(i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tables;

    #[test]
    fn checksum_roundtrip() {
        let mut table = test_tables::build_rsdt(&[0x1000, 0x2000]);
        assert!(checksum_valid(&table));
        // Corrupt one byte: the checksum must fail.
        table[40] ^= 0xFF;
        assert!(!checksum_valid(&table));
    }

    #[test]
    fn sdt_header_fields() {
        let table = test_tables::build_rsdt(&[0x1234_5678]);
        let header = SdtHeader::parse(&table).unwrap();
        assert_eq!(header.signature_bytes(), b"RSDT");
        assert_eq!(header.length as usize, table.len());
        assert_eq!(header.revision, 1);
        assert_eq!(&header.oem_id, b"RUSTOS");
        header.validate(&table, b"RSDT").unwrap();
    }

    #[test]
    fn sdt_header_rejects_wrong_signature() {
        let table = test_tables::build_rsdt(&[]);
        let header = SdtHeader::parse(&table).unwrap();
        assert_eq!(
            header.validate(&table, b"XSDT"),
            Err(AcpiError::BadSignature)
        );
    }

    #[test]
    fn sdt_header_rejects_bad_checksum() {
        let mut table = test_tables::build_rsdt(&[0x1000]);
        table[20] ^= 0x01; // break the checksum without touching the header fields
        let header = SdtHeader::parse(&table).unwrap();
        assert_eq!(
            header.validate(&table, b"RSDT"),
            Err(AcpiError::BadChecksum)
        );
    }

    #[test]
    fn sdt_header_rejects_length_overrun() {
        let mut table = test_tables::build_rsdt(&[0x1000]);
        // Lie about the length: claim 4 KiB in a ~40-byte buffer.
        table[4..8].copy_from_slice(&4096u32.to_le_bytes());
        test_tables::fix_sdt_checksum(&mut table);
        let header = SdtHeader::parse(&table).unwrap();
        assert_eq!(header.validate(&table, b"RSDT"), Err(AcpiError::BadLength));
    }

    #[test]
    fn sdt_header_rejects_short_buffer() {
        assert_eq!(SdtHeader::parse(&[0u8; 35]), Err(AcpiError::TooShort));
        assert_eq!(parse_sdt(&[0u8; 10], b"RSDT"), Err(AcpiError::TooShort));
    }

    #[test]
    fn rsdt_enumerates_entries() {
        let table = test_tables::build_rsdt(&[0x1000, 0x2000, 0x3000]);
        let rsdt = Rsdt::parse(&table).unwrap();
        assert_eq!(rsdt.entry_count(), 3);
        assert_eq!(rsdt.entry(0), Some(0x1000));
        assert_eq!(rsdt.entry(2), Some(0x3000));
        assert_eq!(rsdt.entry(3), None);
        assert_eq!(
            rsdt.entries().collect::<Vec<_>>(),
            vec![0x1000, 0x2000, 0x3000]
        );
    }

    #[test]
    fn rsdt_rejects_bad_signature_and_length() {
        let table = test_tables::build_xsdt(&[0x1000]);
        assert_eq!(Rsdt::parse(&table), Err(AcpiError::BadSignature));

        // RSDT whose body is not a whole number of u32 entries.
        let mut table = test_tables::build_rsdt(&[0x1000]);
        table.truncate(table.len() - 2);
        let len = table.len() as u32;
        table[4..8].copy_from_slice(&len.to_le_bytes());
        test_tables::fix_sdt_checksum(&mut table);
        assert_eq!(Rsdt::parse(&table), Err(AcpiError::BadLength));
    }

    #[test]
    fn xsdt_enumerates_64bit_entries() {
        let table = test_tables::build_xsdt(&[0x1_0000_0000, 0x2_0000_0000]);
        let xsdt = Xsdt::parse(&table).unwrap();
        assert_eq!(xsdt.entry_count(), 2);
        assert_eq!(xsdt.entry(0), Some(0x1_0000_0000));
        assert_eq!(xsdt.entry(1), Some(0x2_0000_0000));
        assert_eq!(xsdt.entry(2), None);
        assert_eq!(
            xsdt.entries().collect::<Vec<_>>(),
            vec![0x1_0000_0000, 0x2_0000_0000]
        );
    }

    #[test]
    fn xsdt_rejects_bad_signature() {
        let table = test_tables::build_rsdt(&[0x1000]);
        assert_eq!(Xsdt::parse(&table), Err(AcpiError::BadSignature));
    }

    #[test]
    fn generic_address_parse() {
        let mut bytes = [0u8; 12];
        bytes[0] = 1; // system I/O
        bytes[1] = 16; // 16 bits wide
        bytes[4..12].copy_from_slice(&0x400u64.to_le_bytes());
        let gas = GenericAddress::parse_or_zero(&bytes, 0);
        assert!(gas.is_io());
        assert!(!gas.is_memory());
        assert!(gas.is_present());
        assert_eq!(gas.as_io_port(), Some(0x400));

        // A short buffer parses as a zero (absent) GAS.
        let absent = GenericAddress::parse_or_zero(&bytes, 4);
        assert!(!absent.is_present());
        assert_eq!(absent.as_io_port(), None);

        // A memory-space GAS is not an I/O port.
        let mut mem = [0u8; 12];
        mem[0] = 0;
        mem[4..12].copy_from_slice(&0xFED0_0000u64.to_le_bytes());
        let gas = GenericAddress::parse_or_zero(&mem, 0);
        assert!(gas.is_memory());
        assert_eq!(gas.as_io_port(), None);
    }
}
