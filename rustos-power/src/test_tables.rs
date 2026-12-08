//! Synthetic ACPI table builders for host tests.
//!
//! Every builder produces a table with a correct checksum, so a
//! test that wants a *bad* table corrupts one byte afterwards (and
//! re-fixes the checksum when the corruption is meant to be in a
//! field rather than in the checksum itself).
//!
//! This module exists only for tests (`#[cfg(test)]`).

/// Set the SDT checksum byte (offset 9) so the whole buffer sums
/// to 0 mod 256. The buffer's length field must already be right.
pub fn fix_sdt_checksum(buf: &mut [u8]) {
    buf[9] = 0;
    let sum: u8 = buf.iter().fold(0u8, |s, &b| s.wrapping_add(b));
    buf[9] = (0u8).wrapping_sub(sum);
}

/// Set the RSDP v1 checksum byte (offset 8) so the first 20 bytes
/// sum to 0 mod 256.
pub fn fix_rsdp_v1_checksum(buf: &mut [u8]) {
    buf[8] = 0;
    let sum: u8 = buf[..20].iter().fold(0u8, |s, &b| s.wrapping_add(b));
    buf[8] = (0u8).wrapping_sub(sum);
}

/// Fix both the v1 checksum (offset 8, first 20 bytes) and the
/// extended checksum (offset 32, all 36 bytes) of a v2 RSDP.
pub fn fix_rsdp_checksums(buf: &mut [u8]) {
    fix_rsdp_v1_checksum(buf);
    buf[32] = 0;
    let sum: u8 = buf[..36].iter().fold(0u8, |s, &b| s.wrapping_add(b));
    buf[32] = (0u8).wrapping_sub(sum);
}

/// A 36-byte SDT header for `sig`, with OEM id `"RUSTOS"`.
pub fn sdt_header(sig: &[u8; 4], length: u32, revision: u8) -> Vec<u8> {
    let mut header = vec![0u8; 36];
    header[0..4].copy_from_slice(sig);
    header[4..8].copy_from_slice(&length.to_le_bytes());
    header[8] = revision;
    header[10..16].copy_from_slice(b"RUSTOS");
    header[16..24].copy_from_slice(b"RUSTOSTB");
    header
}

/// A 12-byte Generic Address Structure.
pub fn gas_bytes(address_space: u8, bit_width: u8, address: u64) -> [u8; 12] {
    let mut gas = [0u8; 12];
    gas[0] = address_space;
    gas[1] = bit_width;
    gas[4..12].copy_from_slice(&address.to_le_bytes());
    gas
}

/// A revision-0/1 RSDP (20 bytes) pointing at `rsdt_address`.
pub fn build_rsdp_v1(rsdt_address: u32) -> Vec<u8> {
    let mut rsdp = vec![0u8; 20];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"RUSTOS");
    rsdp[15] = 0; // revision 0 (ACPI 1.0)
    rsdp[16..20].copy_from_slice(&rsdt_address.to_le_bytes());
    fix_rsdp_v1_checksum(&mut rsdp);
    rsdp
}

/// A revision-2 RSDP (36 bytes) pointing at `rsdt_address` and
/// `xsdt_address`.
pub fn build_rsdp_v2(rsdt_address: u32, xsdt_address: u64) -> Vec<u8> {
    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"RUSTOS");
    rsdp[15] = 2; // revision 2 (ACPI 2.0+)
    rsdp[16..20].copy_from_slice(&rsdt_address.to_le_bytes());
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&xsdt_address.to_le_bytes());
    fix_rsdp_checksums(&mut rsdp);
    rsdp
}

/// An RSDT (signature `"RSDT"`) with the given 32-bit entries.
pub fn build_rsdt(entries: &[u32]) -> Vec<u8> {
    let length = 36 + entries.len() * 4;
    let mut table = sdt_header(b"RSDT", length as u32, 1);
    for entry in entries {
        table.extend_from_slice(&entry.to_le_bytes());
    }
    fix_sdt_checksum(&mut table);
    table
}

/// An XSDT (signature `"XSDT"`) with the given 64-bit entries.
pub fn build_xsdt(entries: &[u64]) -> Vec<u8> {
    let length = 36 + entries.len() * 8;
    let mut table = sdt_header(b"XSDT", length as u32, 1);
    for entry in entries {
        table.extend_from_slice(&entry.to_le_bytes());
    }
    fix_sdt_checksum(&mut table);
    table
}

/// A revision-1 FADT (116 bytes) with the given PM1 control blocks
/// and DSDT address. PM1a event block is 0x400, PM1 control length
/// is 2 bytes, and there is no reset register (revision 1 has
/// none).
pub fn build_fadt_rev1(pm1a_cnt_blk: u32, pm1b_cnt_blk: u32, dsdt: u32) -> Vec<u8> {
    let mut table = sdt_header(b"FACP", 116, 1);
    table.resize(116, 0);
    table[36..40].copy_from_slice(&0x100u32.to_le_bytes()); // FIRMWARE_CTRL
    table[40..44].copy_from_slice(&dsdt.to_le_bytes()); // DSDT
    table[46..48].copy_from_slice(&9u16.to_le_bytes()); // SCI_INT
    table[56..60].copy_from_slice(&0x400u32.to_le_bytes()); // PM1a_EVT_BLK
    table[64..68].copy_from_slice(&pm1a_cnt_blk.to_le_bytes()); // PM1a_CNT_BLK
    table[68..72].copy_from_slice(&pm1b_cnt_blk.to_le_bytes()); // PM1b_CNT_BLK
    table[88] = 4; // PM1_EVT_LEN
    table[89] = 2; // PM1_CNT_LEN
    fix_sdt_checksum(&mut table);
    table
}

/// A revision-2 FADT (244 bytes) whose PM1 control blocks come from
/// the X_ GAS fields: legacy PM1a is `legacy_pm1a`, `X_PM1a_CNT_BLK`
/// is system I/O at `x_pm1a` (0 = absent), `X_PM1b_CNT_BLK` is
/// system I/O at `x_pm1b` (0 = absent). `X_DSDT` is 0x7F00_1000
/// and the legacy DSDT is 0x1000, so the X_ field must win.
pub fn build_fadt_rev2_pm1_x(legacy_pm1a: u32, x_pm1a: u64, x_pm1b: u64) -> Vec<u8> {
    let mut table = sdt_header(b"FACP", 244, 2);
    table.resize(244, 0);
    table[36..40].copy_from_slice(&0x100u32.to_le_bytes()); // FIRMWARE_CTRL
    table[40..44].copy_from_slice(&0x1000u32.to_le_bytes()); // DSDT
    table[46..48].copy_from_slice(&9u16.to_le_bytes()); // SCI_INT
    table[56..60].copy_from_slice(&0x400u32.to_le_bytes()); // PM1a_EVT_BLK
    table[64..68].copy_from_slice(&legacy_pm1a.to_le_bytes()); // PM1a_CNT_BLK
    table[88] = 4; // PM1_EVT_LEN
    table[89] = 2; // PM1_CNT_LEN
    table[132..140].copy_from_slice(&0x7F00_2000u64.to_le_bytes()); // X_FIRMWARE_CTRL
    table[140..148].copy_from_slice(&0x7F00_1000u64.to_le_bytes()); // X_DSDT
    if x_pm1a != 0 {
        table[172..184].copy_from_slice(&gas_bytes(1, 16, x_pm1a)); // X_PM1a_CNT_BLK
    }
    if x_pm1b != 0 {
        table[184..196].copy_from_slice(&gas_bytes(1, 16, x_pm1b)); // X_PM1b_CNT_BLK
    }
    fix_sdt_checksum(&mut table);
    table
}

/// A revision-2 FADT (244 bytes) with a reset register: system I/O
/// at `reset_port`, reset value `reset_value`. PM1a control block
/// is 0x400 so a [`crate::power::PowerControl`] builds from it.
pub fn build_fadt_rev2_reset(reset_port: u64, reset_value: u8) -> Vec<u8> {
    let mut table = build_fadt_rev2_pm1_x(0x400, 0, 0);
    if reset_port != 0 {
        table[116..128].copy_from_slice(&gas_bytes(1, 8, reset_port)); // RESET_REG
        table[128] = reset_value; // RESET_VALUE
    }
    fix_sdt_checksum(&mut table);
    table
}

/// A MADT (signature `"APIC"`) with the given local APIC address
/// and entry byte-strings concatenated after the header. Flags are
/// set to PCAT_COMPAT (1).
pub fn build_madt(local_apic_address: u32, entries: &[Vec<u8>]) -> Vec<u8> {
    let body_len: usize = entries.iter().map(|e| e.len()).sum();
    let length = 44 + body_len;
    let mut table = sdt_header(b"APIC", length as u32, 1);
    table.resize(44, 0);
    table[36..40].copy_from_slice(&local_apic_address.to_le_bytes());
    table[40..44].copy_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
    for entry in entries {
        table.extend_from_slice(entry);
    }
    fix_sdt_checksum(&mut table);
    table
}

/// A MADT type-0 entry: processor local APIC (8 bytes).
pub fn madt_local_apic(processor_uid: u8, apic_id: u8, flags: u32) -> Vec<u8> {
    let mut entry = vec![0u8; 8];
    entry[0] = 0; // type
    entry[1] = 8; // length
    entry[2] = processor_uid;
    entry[3] = apic_id;
    entry[4..8].copy_from_slice(&flags.to_le_bytes());
    entry
}

/// A MADT type-1 entry: I/O APIC (12 bytes).
pub fn madt_ioapic(ioapic_id: u8, address: u32, gsi_base: u32) -> Vec<u8> {
    let mut entry = vec![0u8; 12];
    entry[0] = 1; // type
    entry[1] = 12; // length
    entry[2] = ioapic_id;
    entry[4..8].copy_from_slice(&address.to_le_bytes());
    entry[8..12].copy_from_slice(&gsi_base.to_le_bytes());
    entry
}

/// Wrap an AML body in a DSDT table (signature `"DSDT"`).
pub fn wrap_dsdt(body: &[u8]) -> Vec<u8> {
    let length = 36 + body.len();
    let mut table = sdt_header(b"DSDT", length as u32, 1);
    table.extend_from_slice(body);
    fix_sdt_checksum(&mut table);
    table
}

/// A DSDT whose body is `NameOp "_S5_" PackageOp` with a 4-element
/// package of `BytePrefix` integers: SLP_TYP `a`, SLP_TYP `b`,
/// 0, 0. The PkgLength is computed exactly: 1 (PkgLength) + 1
/// (count) + 2 + 2 + 1 + 1 = 8.
pub fn build_dsdt_with_s5(a: u8, b: u8) -> Vec<u8> {
    let body = vec![
        0x08, b'_', b'S', b'5', b'_', // NameOp "_S5_"
        0x12, 0x08, // PackageOp, PkgLength = 8
        0x04, // 4 elements
        0x0A, a, // BytePrefix SLP_TYP_a
        0x0A, b,    // BytePrefix SLP_TYP_b
        0x00, // ZeroOp (reserved)
        0x00, // ZeroOp (reserved)
    ];
    wrap_dsdt(&body)
}

/// A DSDT with no `\_S5` object in it (a bare `ScopeOp "_SB_"`).
pub fn build_dsdt_without_s5() -> Vec<u8> {
    wrap_dsdt(&[0x10, 0x0B, b'_', b'S', b'B', b'_'])
}
