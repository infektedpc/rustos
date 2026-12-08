//! RSDP discovery: the Root System Description Pointer.
//!
//! Two ways to find it:
//!
//! * **BIOS scan** — the classic path: read the EBDA base from the
//!   word at `0x40E`, scan the first 1 KiB of the EBDA in 16-byte
//!   steps for the `"RSD PTR "` signature, then scan the BIOS ROM
//!   area `0xE0000..0xFFFFF` the same way. See [`discover_rsdp`].
//! * **UEFI handoff** — on UEFI the bootloader finds the RSDP in
//!   the EFI configuration table and hands its physical address to
//!   the kernel. This crate never pretends to read UEFI tables
//!   itself; the caller passes the address straight to
//!   [`Rsdp::parse_from`].
//!
//! Both paths end at the same place: a physical address whose bytes
//! are parsed by [`Rsdp::parse`] (pure, host-testable) or read
//! through a [`BiosMemory`] by [`Rsdp::parse_from`].

use crate::error::AcpiError;
use crate::tables::checksum_valid;

/// The 8-byte RSDP signature.
pub const RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";

/// Address of the word holding the EBDA segment (real-mode address
/// `0x40E`; the EBDA base is the segment shifted left 4).
pub const EBDA_POINTER_ADDR: u32 = 0x40E;

/// How many bytes of the EBDA to scan for the RSDP.
pub const EBDA_SCAN_LEN: usize = 1024;

/// Start of the BIOS ROM area scanned for the RSDP.
pub const BIOS_ROM_START: u32 = 0xE_0000;

/// End (exclusive) of the BIOS ROM area scanned for the RSDP.
pub const BIOS_ROM_END: u32 = 0x10_0000;

/// Step between candidate RSDP addresses (the signature is
/// 16-byte aligned by the spec).
pub const RSDP_SCAN_STEP: usize = 16;

/// Length of a revision-1 RSDP (ACPI 1.0).
pub const RSDP_V1_LEN: usize = 20;

/// Length of a revision-2+ RSDP (ACPI 2.0 and later).
pub const RSDP_V2_LEN: usize = 36;

/// A parsed Root System Description Pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rsdp {
    /// OEM identifier (6 ASCII bytes).
    pub oem_id: [u8; 6],
    /// RSDP revision: 0/1 = ACPI 1.0 (RSDT only), 2+ = ACPI 2.0+
    /// (XSDT available).
    pub revision: u8,
    /// 32-bit physical address of the RSDT.
    pub rsdt_address: u32,
    /// 64-bit physical address of the XSDT (0 when revision < 2).
    pub xsdt_address: u64,
    /// Total RSDP length: 20 for revision 1, 36 for revision 2+.
    pub length: u32,
}

impl Rsdp {
    /// Parse an RSDP from its bytes. Validates the signature, the
    /// v1 checksum (first 20 bytes) and, for revision 2+, the
    /// extended checksum (all 36 bytes).
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        if bytes.len() < RSDP_V1_LEN {
            return Err(AcpiError::TooShort);
        }
        if &bytes[0..8] != RSDP_SIGNATURE {
            return Err(AcpiError::BadSignature);
        }
        if !checksum_valid(&bytes[..RSDP_V1_LEN]) {
            return Err(AcpiError::BadChecksum);
        }
        let revision = bytes[15];
        let mut rsdp = Self {
            oem_id: [
                bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
            ],
            revision,
            rsdt_address: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            xsdt_address: 0,
            length: RSDP_V1_LEN as u32,
        };
        if revision >= 2 {
            if bytes.len() < RSDP_V2_LEN {
                return Err(AcpiError::TooShort);
            }
            let length = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            if length < RSDP_V2_LEN as u32 || length as usize > bytes.len() {
                return Err(AcpiError::BadLength);
            }
            if !checksum_valid(&bytes[..length as usize]) {
                return Err(AcpiError::BadChecksum);
            }
            rsdp.xsdt_address = u64::from_le_bytes([
                bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
                bytes[31],
            ]);
            rsdp.length = length;
        }
        Ok(rsdp)
    }

    /// True when this RSDP carries a usable XSDT address
    /// (revision 2+ and a non-zero XSDT pointer).
    pub fn has_xsdt(&self) -> bool {
        self.revision >= 2 && self.xsdt_address != 0
    }

    /// Read an RSDP from physical memory at `address` and parse it.
    /// `address` comes from [`discover_rsdp`] (BIOS scan) or from
    /// the UEFI configuration table handed in by the bootloader.
    pub fn parse_from<M: BiosMemory>(mem: &M, address: u32) -> Result<Self, AcpiError> {
        let mut buf = [0u8; RSDP_V2_LEN];
        mem.read_bytes(address, &mut buf[..RSDP_V1_LEN]);
        // The revision byte tells us whether the extra 16 bytes
        // exist; re-read the whole structure when they do so the
        // extended checksum covers the right bytes.
        if buf[15] >= 2 {
            mem.read_bytes(address, &mut buf);
        }
        Self::parse(&buf)
    }
}

/// Physical-memory access for RSDP discovery and parsing. A kernel
/// implements this over its identity-mapped low memory (or over the
/// bootloader's memory map); host tests use an in-memory fake.
pub trait BiosMemory {
    /// Read a little-endian 16-bit word at physical `address`.
    fn read_u16(&self, address: u32) -> u16;
    /// Fill `buf` with the bytes starting at physical `address`.
    /// Bytes outside the mapped region read as zero.
    fn read_bytes(&self, address: u32, buf: &mut [u8]);
}

/// Scan a byte slice for the RSDP signature at 16-byte-aligned
/// offsets, returning the offset of the first candidate whose v1
/// checksum validates. Returns `None` when no valid RSDP is in the
/// slice. (A candidate with the right signature but a bad checksum
/// is skipped, not reported — the scan keeps looking, exactly as a
/// BIOS scan does over the ROM area.)
pub fn find_rsdp_in(bytes: &[u8]) -> Option<usize> {
    let mut offset = 0;
    while offset + RSDP_V1_LEN <= bytes.len() {
        if &bytes[offset..offset + 8] == RSDP_SIGNATURE
            && checksum_valid(&bytes[offset..offset + RSDP_V1_LEN])
        {
            return Some(offset);
        }
        offset += RSDP_SCAN_STEP;
    }
    None
}

/// Discover the RSDP the BIOS way: scan the EBDA (base from the
/// word at `0x40E`, first 1 KiB), then the BIOS ROM area
/// `0xE0000..0xFFFFF`. Returns the physical address of the RSDP,
/// or `None` when neither region contains one.
///
/// On UEFI systems this scan is not the path — the bootloader hands
/// the RSDP address from the EFI configuration table straight to
/// [`Rsdp::parse_from`].
pub fn discover_rsdp<M: BiosMemory>(mem: &M) -> Option<u32> {
    // EBDA: the word at 0x40E is the EBDA segment; the base is the
    // segment shifted left 4. A zero segment means "no EBDA".
    let ebda_segment = mem.read_u16(EBDA_POINTER_ADDR);
    if ebda_segment != 0 {
        let ebda_base = (ebda_segment as u32) << 4;
        let mut region = [0u8; EBDA_SCAN_LEN];
        mem.read_bytes(ebda_base, &mut region);
        if let Some(offset) = find_rsdp_in(&region) {
            return Some(ebda_base + offset as u32);
        }
    }

    // BIOS ROM area, scanned in chunks so the caller never has to
    // back a 128 KiB buffer.
    const CHUNK: usize = 4096;
    let mut chunk = [0u8; CHUNK];
    let mut addr = BIOS_ROM_START;
    while addr < BIOS_ROM_END {
        let remaining = (BIOS_ROM_END - addr) as usize;
        let take = remaining.min(CHUNK);
        mem.read_bytes(addr, &mut chunk[..take]);
        if let Some(offset) = find_rsdp_in(&chunk[..take]) {
            return Some(addr + offset as u32);
        }
        addr += take as u32;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tables;

    /// In-memory [`BiosMemory`] for tests: a sparse map of
    /// address -> bytes, everything else reads as zero.
    struct MockBiosMemory {
        regions: Vec<(u32, Vec<u8>)>,
    }

    impl MockBiosMemory {
        fn new() -> Self {
            Self {
                regions: Vec::new(),
            }
        }
        fn put(&mut self, addr: u32, data: &[u8]) {
            self.regions.push((addr, data.to_vec()));
        }
        fn put_u16(&mut self, addr: u32, value: u16) {
            self.put(addr, &value.to_le_bytes());
        }
    }

    impl BiosMemory for MockBiosMemory {
        fn read_u16(&self, address: u32) -> u16 {
            let mut buf = [0u8; 2];
            self.read_bytes(address, &mut buf);
            u16::from_le_bytes(buf)
        }
        fn read_bytes(&self, address: u32, buf: &mut [u8]) {
            for (i, slot) in buf.iter_mut().enumerate() {
                let addr = address + i as u32;
                *slot = self
                    .regions
                    .iter()
                    .find(|(base, data)| addr >= *base && addr < base + data.len() as u32)
                    .map(|(base, data)| data[(addr - base) as usize])
                    .unwrap_or(0);
            }
        }
    }

    #[test]
    fn rsdp_v1_parses() {
        let bytes = test_tables::build_rsdp_v1(0x1000);
        let rsdp = Rsdp::parse(&bytes).unwrap();
        assert_eq!(rsdp.revision, 0);
        assert_eq!(rsdp.rsdt_address, 0x1000);
        assert_eq!(rsdp.xsdt_address, 0);
        assert_eq!(rsdp.length, 20);
        assert!(!rsdp.has_xsdt());
        assert_eq!(&rsdp.oem_id, b"RUSTOS");
    }

    #[test]
    fn rsdp_v2_parses_with_xsdt() {
        let bytes = test_tables::build_rsdp_v2(0x1000, 0x2_0000_0000);
        let rsdp = Rsdp::parse(&bytes).unwrap();
        assert_eq!(rsdp.revision, 2);
        assert_eq!(rsdp.rsdt_address, 0x1000);
        assert_eq!(rsdp.xsdt_address, 0x2_0000_0000);
        assert_eq!(rsdp.length, 36);
        assert!(rsdp.has_xsdt());
    }

    #[test]
    fn rsdp_rejects_bad_signature() {
        let mut bytes = test_tables::build_rsdp_v1(0x1000);
        bytes[0] = b'X';
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::BadSignature));
    }

    #[test]
    fn rsdp_rejects_bad_v1_checksum() {
        let mut bytes = test_tables::build_rsdp_v1(0x1000);
        bytes[16] ^= 0x01; // change the RSDT address without fixing the checksum
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::BadChecksum));
    }

    #[test]
    fn rsdp_rejects_bad_extended_checksum() {
        let mut bytes = test_tables::build_rsdp_v2(0x1000, 0x2_0000_0000);
        // Break the extended checksum only: fix the v1 checksum
        // after corrupting a byte in the v2 extension.
        bytes[24] ^= 0x01;
        test_tables::fix_rsdp_v1_checksum(&mut bytes);
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::BadChecksum));
    }

    #[test]
    fn rsdp_rejects_short_buffer() {
        assert_eq!(Rsdp::parse(&[0u8; 19]), Err(AcpiError::TooShort));
        // A v2 RSDP truncated to its v1 prefix is too short.
        let bytes = test_tables::build_rsdp_v2(0x1000, 0x2000);
        assert_eq!(Rsdp::parse(&bytes[..20]), Err(AcpiError::TooShort));
    }

    #[test]
    fn rsdp_rejects_bad_v2_length() {
        let mut bytes = test_tables::build_rsdp_v2(0x1000, 0x2000);
        bytes[20..24].copy_from_slice(&16u32.to_le_bytes()); // length < 36
        test_tables::fix_rsdp_checksums(&mut bytes);
        assert_eq!(Rsdp::parse(&bytes), Err(AcpiError::BadLength));
    }

    #[test]
    fn find_rsdp_in_scans_16_byte_steps() {
        let mut region = vec![0u8; 512];
        let rsdp = test_tables::build_rsdp_v1(0x1000);
        // Place it at an unaligned offset: must NOT be found.
        region[17..17 + rsdp.len()].copy_from_slice(&rsdp);
        assert_eq!(find_rsdp_in(&region), None);
        // Place it at an aligned offset: found.
        region[32..32 + rsdp.len()].copy_from_slice(&rsdp);
        assert_eq!(find_rsdp_in(&region), Some(32));
    }

    #[test]
    fn find_rsdp_in_skips_bad_checksum_candidate() {
        let mut region = vec![0u8; 256];
        let mut bad = test_tables::build_rsdp_v1(0x1000);
        bad[16] ^= 0x01; // bad checksum, right signature
        let good = test_tables::build_rsdp_v1(0x2000);
        region[0..bad.len()].copy_from_slice(&bad);
        region[64..64 + good.len()].copy_from_slice(&good);
        assert_eq!(find_rsdp_in(&region), Some(64));
    }

    #[test]
    fn discover_rsdp_finds_ebda_first() {
        let mut mem = MockBiosMemory::new();
        let ebda_base = 0x9FC00u32;
        mem.put_u16(EBDA_POINTER_ADDR, (ebda_base >> 4) as u16);
        let rsdp = test_tables::build_rsdp_v2(0x1000, 0x2000);
        mem.put(ebda_base + 0x40, &rsdp);
        // Also plant one in the ROM area: the EBDA hit must win.
        let rom_rsdp = test_tables::build_rsdp_v1(0x3000);
        mem.put(0xF0000, &rom_rsdp);
        assert_eq!(discover_rsdp(&mem), Some(ebda_base + 0x40));
    }

    #[test]
    fn discover_rsdp_falls_back_to_bios_rom() {
        let mut mem = MockBiosMemory::new();
        mem.put_u16(EBDA_POINTER_ADDR, 0); // no EBDA
        let rsdp = test_tables::build_rsdp_v1(0x1000);
        mem.put(0xE1230, &rsdp);
        assert_eq!(discover_rsdp(&mem), Some(0xE1230));
    }

    #[test]
    fn discover_rsdp_returns_none_when_absent() {
        let mem = MockBiosMemory::new();
        assert_eq!(discover_rsdp(&mem), None);
    }

    #[test]
    fn parse_from_reads_uefi_handed_address() {
        // The UEFI path: the bootloader hands us the address, we
        // just read and parse the bytes there.
        let mut mem = MockBiosMemory::new();
        let bytes = test_tables::build_rsdp_v2(0x1000, 0x2_0000_0000);
        mem.put(0x7F00_0000, &bytes);
        let rsdp = Rsdp::parse_from(&mem, 0x7F00_0000).unwrap();
        assert_eq!(rsdp.rsdt_address, 0x1000);
        assert_eq!(rsdp.xsdt_address, 0x2_0000_0000);
        assert!(rsdp.has_xsdt());
    }

    #[test]
    fn parse_from_v1_reads_only_20_bytes() {
        let mut mem = MockBiosMemory::new();
        let bytes = test_tables::build_rsdp_v1(0x1000);
        mem.put(0x500, &bytes);
        let rsdp = Rsdp::parse_from(&mem, 0x500).unwrap();
        assert_eq!(rsdp.revision, 0);
        assert_eq!(rsdp.rsdt_address, 0x1000);
    }
}
