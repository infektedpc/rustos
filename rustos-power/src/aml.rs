//! Minimal AML scanning: find the `\_S5` object in a DSDT and read
//! its SLP_TYP values.
//!
//! This is deliberately *not* an AML interpreter. A real DSDT's
//! `\_S5` is almost always a plain `Name` of a 4-element package of
//! integers, laid out as:
//!
//! ```text
//! NameOp (0x08) "_S5_" PackageOp (0x12) PkgLength NumElements
//!     SLP_TYP_a SLP_TYP_b Reserved Reserved
//! ```
//!
//! where each element is usually `BytePrefix (0x0A) + value`, but
//! may also be `ZeroOp (0x00)`, `OneOp (0x01)`, `WordPrefix (0x0B)
//! + u16` or `DWordPrefix (0x0C) + u32`. This module decodes exactly
//! that shape and nothing else. Anything fancier — a `\_S5` built by
//! a method, a package with named references, a `\_S5` whose
//! elements are computed — is out of scope and reported as
//! [`AcpiError::MalformedAml`]; the caller then falls back to
//! caller-supplied SLP_TYP values (see [`crate::power::SlpTyp`]).

use crate::error::AcpiError;
use crate::tables::SdtHeader;

/// The two SLP_TYP values from a `\_S5` package: `a` is written to
/// the PM1a control block, `b` to the PM1b control block (when one
/// exists). Each is a 3-bit value (0..=7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlpTyp {
    /// SLP_TYP for the PM1a control block.
    pub a: u8,
    /// SLP_TYP for the PM1b control block.
    pub b: u8,
}

impl SlpTyp {
    /// Build from raw values, rejecting anything outside 0..=7.
    pub fn new(a: u8, b: u8) -> Result<Self, AcpiError> {
        if a > 7 || b > 7 {
            return Err(AcpiError::InvalidSlpTyp);
        }
        Ok(Self { a, b })
    }
}

/// AML opcodes this scanner understands.
mod op {
    /// `NameOp`: `0x08 NameString object`.
    pub const NAME: u8 = 0x08;
    /// `PackageOp`: `0x12 PkgLength NumElements elements...`.
    pub const PACKAGE: u8 = 0x12;
    /// `ZeroOp`: the integer 0.
    pub const ZERO: u8 = 0x00;
    /// `OneOp`: the integer 1.
    pub const ONE: u8 = 0x01;
    /// `BytePrefix`: `0x0A + u8`.
    pub const BYTE_PREFIX: u8 = 0x0A;
    /// `WordPrefix`: `0x0B + u16`.
    pub const WORD_PREFIX: u8 = 0x0B;
    /// `DWordPrefix`: `0x0C + u32`.
    pub const DWORD_PREFIX: u8 = 0x0C;
}

/// Decode one AML integer at `bytes[pos..]`, returning the value
/// and the position just past it. Understands `ZeroOp`, `OneOp`,
/// `BytePrefix`, `WordPrefix` and `DWordPrefix` only.
pub fn decode_aml_integer(bytes: &[u8], pos: usize) -> Result<(u64, usize), AcpiError> {
    let opcode = bytes.get(pos).copied().ok_or(AcpiError::MalformedAml)?;
    match opcode {
        op::ZERO => Ok((0, pos + 1)),
        op::ONE => Ok((1, pos + 1)),
        op::BYTE_PREFIX => {
            let value = bytes.get(pos + 1).copied().ok_or(AcpiError::MalformedAml)?;
            Ok((value as u64, pos + 2))
        }
        op::WORD_PREFIX => {
            let lo = bytes.get(pos + 1).copied().ok_or(AcpiError::MalformedAml)?;
            let hi = bytes.get(pos + 2).copied().ok_or(AcpiError::MalformedAml)?;
            Ok((u16::from_le_bytes([lo, hi]) as u64, pos + 3))
        }
        op::DWORD_PREFIX => {
            let b = bytes.get(pos + 1..pos + 5).ok_or(AcpiError::MalformedAml)?;
            Ok((u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64, pos + 5))
        }
        _ => Err(AcpiError::MalformedAml),
    }
}

/// Decode an AML `PkgLength` at `bytes[pos..]`, returning the
/// package length and the position just past the length bytes.
/// The length includes the PkgLength bytes themselves; the top two
/// bits of the first byte count the following bytes (0–3).
fn decode_pkg_length(bytes: &[u8], pos: usize) -> Result<(usize, usize), AcpiError> {
    let first = bytes.get(pos).copied().ok_or(AcpiError::MalformedAml)?;
    let follow = (first >> 6) as usize;
    if follow > 3 {
        return Err(AcpiError::MalformedAml);
    }
    let mut length = (first & 0x0F) as usize;
    for i in 0..follow {
        let byte = bytes
            .get(pos + 1 + i)
            .copied()
            .ok_or(AcpiError::MalformedAml)?;
        length |= (byte as usize) << (4 + i * 8);
    }
    Ok((length, pos + 1 + follow))
}

/// Find the `\_S5` object in a DSDT table buffer and extract its
/// SLP_TYP values.
///
/// `dsdt` is the whole DSDT table (36-byte SDT header + AML body);
/// the header is validated (`"DSDT"` signature) and the scan runs
/// over the body only. Returns [`AcpiError::S5NotFound`] when the
/// body has no `NameOp "_S5_"` package, and
/// [`AcpiError::MalformedAml`] when it has one that does not decode
/// as a package of at least two integer elements.
pub fn find_s5_slp_typ(dsdt: &[u8]) -> Result<SlpTyp, AcpiError> {
    let header = SdtHeader::parse(dsdt)?;
    if &header.signature != b"DSDT" {
        return Err(AcpiError::BadSignature);
    }
    let body_start = SdtHeader::SIZE;
    let body_end = (header.length as usize).min(dsdt.len());
    if body_end < body_start {
        return Err(AcpiError::BadLength);
    }
    let body = &dsdt[body_start..body_end];
    find_s5_in_body(body)
}

/// Scan an AML body (no SDT header) for `\_S5`. Split out so the
/// package decoding is testable without a wrapping table.
fn find_s5_in_body(body: &[u8]) -> Result<SlpTyp, AcpiError> {
    // "_S5_" is 4 bytes; a NameOp must precede it.
    const NAME_LEN: usize = 4;
    let mut i = 0;
    while i + 1 + NAME_LEN <= body.len() {
        if body[i] == op::NAME && &body[i + 1..i + 1 + NAME_LEN] == b"_S5_" {
            // A "_S5_" name that is not a package of integers is
            // malformed, not "not found": report it instead of
            // silently scanning past it.
            return parse_s5_package(body, i + 1 + NAME_LEN);
        }
        i += 1;
    }
    Err(AcpiError::S5NotFound)
}

/// Parse the package following a `NameOp "_S5_"`: `PackageOp`,
/// `PkgLength`, element count, then at least two integer elements.
fn parse_s5_package(body: &[u8], pos: usize) -> Result<SlpTyp, AcpiError> {
    let opcode = body.get(pos).copied().ok_or(AcpiError::MalformedAml)?;
    if opcode != op::PACKAGE {
        return Err(AcpiError::MalformedAml);
    }
    let (pkg_length, mut p) = decode_pkg_length(body, pos + 1)?;
    // The package must at least cover its own length field; a
    // length that runs past the body is malformed.
    if pkg_length < 2 || pos + 1 + pkg_length > body.len() {
        return Err(AcpiError::MalformedAml);
    }
    let count = body.get(p).copied().ok_or(AcpiError::MalformedAml)?;
    if count < 2 {
        return Err(AcpiError::MalformedAml);
    }
    p += 1;
    let (a, p) = decode_aml_integer(body, p)?;
    let (b, _) = decode_aml_integer(body, p)?;
    SlpTyp::new(
        u8::try_from(a).map_err(|_| AcpiError::InvalidSlpTyp)?,
        u8::try_from(b).map_err(|_| AcpiError::InvalidSlpTyp)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tables;

    #[test]
    fn s5_byte_prefix_elements() {
        let dsdt = test_tables::build_dsdt_with_s5(7, 7);
        assert_eq!(find_s5_slp_typ(&dsdt), Ok(SlpTyp { a: 7, b: 7 }));
    }

    #[test]
    fn s5_asymmetric_values() {
        let dsdt = test_tables::build_dsdt_with_s5(5, 3);
        assert_eq!(find_s5_slp_typ(&dsdt), Ok(SlpTyp { a: 5, b: 3 }));
    }

    #[test]
    fn s5_word_prefix_elements() {
        let mut body = vec![
            0x08, b'_', b'S', b'5', b'_', // NameOp "_S5_"
            0x12, 0x0A, // PackageOp, PkgLength = 10
            0x04, // 4 elements
            0x0B, 0x05, 0x00, // WordPrefix 5
            0x0B, 0x02, 0x00, // WordPrefix 2
            0x00, 0x00,
        ];
        let _ = &mut body;
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Ok(SlpTyp { a: 5, b: 2 }));
    }

    #[test]
    fn s5_zero_and_one_elements() {
        let body = vec![
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x06, 0x04, 0x00, 0x01, 0x00, 0x00,
        ];
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Ok(SlpTyp { a: 0, b: 1 }));
    }

    #[test]
    fn s5_dword_prefix_elements() {
        let body = vec![
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x0E, 0x04, 0x0C, 0x06, 0x00, 0x00, 0x00, 0x0C,
            0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Ok(SlpTyp { a: 6, b: 4 }));
    }

    #[test]
    fn s5_multibyte_pkg_length() {
        // PkgLength with one follow byte: first byte 0x40 | 0x08,
        // follow byte 0x00 -> length 8.
        let body = vec![
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x48, 0x00, 0x04, 0x0A, 0x07, 0x0A, 0x07, 0x00,
            0x00,
        ];
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Ok(SlpTyp { a: 7, b: 7 }));
    }

    #[test]
    fn s5_not_found_without_name() {
        let dsdt = test_tables::build_dsdt_without_s5();
        assert_eq!(find_s5_slp_typ(&dsdt), Err(AcpiError::S5NotFound));
    }

    #[test]
    fn s5_name_without_nameop_is_not_found() {
        // "_S5_" bytes with no preceding NameOp (e.g. inside some
        // other object's data) must not be mistaken for the object.
        let body = vec![
            0xFF, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0A, 0x07, 0x0A, 0x07,
        ];
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Err(AcpiError::S5NotFound));
    }

    #[test]
    fn s5_package_with_one_element_is_malformed() {
        let body = vec![
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x06, 0x01, 0x0A, 0x07, 0x00, 0x00,
        ];
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Err(AcpiError::MalformedAml));
    }

    #[test]
    fn s5_value_over_7_is_invalid() {
        let dsdt = test_tables::build_dsdt_with_s5(9, 7);
        assert_eq!(find_s5_slp_typ(&dsdt), Err(AcpiError::InvalidSlpTyp));
    }

    #[test]
    fn s5_wrong_table_signature_rejected() {
        let table = test_tables::build_rsdt(&[]);
        assert_eq!(find_s5_slp_typ(&table), Err(AcpiError::BadSignature));
    }

    #[test]
    fn s5_truncated_package_is_malformed() {
        // NameOp + PackageOp, then the buffer ends mid-package.
        let body = vec![0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0A];
        let dsdt = test_tables::wrap_dsdt(&body);
        assert_eq!(find_s5_slp_typ(&dsdt), Err(AcpiError::MalformedAml));
    }

    #[test]
    fn slp_typ_new_rejects_out_of_range() {
        assert_eq!(SlpTyp::new(8, 0), Err(AcpiError::InvalidSlpTyp));
        assert_eq!(SlpTyp::new(0, 255), Err(AcpiError::InvalidSlpTyp));
        assert_eq!(SlpTyp::new(7, 7), Ok(SlpTyp { a: 7, b: 7 }));
    }

    #[test]
    fn decode_aml_integer_opcodes() {
        assert_eq!(decode_aml_integer(&[0x00], 0), Ok((0, 1)));
        assert_eq!(decode_aml_integer(&[0x01], 0), Ok((1, 1)));
        assert_eq!(decode_aml_integer(&[0x0A, 0xAB], 0), Ok((0xAB, 2)));
        assert_eq!(decode_aml_integer(&[0x0B, 0x34, 0x12], 0), Ok((0x1234, 3)));
        assert_eq!(
            decode_aml_integer(&[0x0C, 0x78, 0x56, 0x34, 0x12], 0),
            Ok((0x12345678, 5))
        );
        assert_eq!(decode_aml_integer(&[0xFF], 0), Err(AcpiError::MalformedAml));
        assert_eq!(decode_aml_integer(&[0x0A], 0), Err(AcpiError::MalformedAml));
    }
}
