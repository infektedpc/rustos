//! HID class (USB HID 1.11): report-descriptor parsing and report
//! decoding for keyboards and mice.
//!
//! A report descriptor is a stream of short items:
//! `prefix byte = (tag << 4) | (type << 2) | size` where size is
//! 0, 1, 2 or 4 bytes of little-endian data. Main items: Input (0x80),
//! Output (0x90), Collection (0xA0), End Collection (0xC0).
//! Global items: Usage Page (0x04), Logical Min/Max (0x14/0x24),
//! Report Size (0x74), Report ID (0x84), Report Count (0x94).
//! Local items: Usage (0x08), Usage Minimum/Maximum (0x18/0x28).

use crate::UsbError;
use alloc::vec::Vec;

/// Usage pages.
pub mod usage_page {
    pub const GENERIC_DESKTOP: u16 = 0x01;
    pub const KEYBOARD: u16 = 0x07;
    pub const BUTTON: u16 = 0x09;
    pub const CONSUMER: u16 = 0x0C;
}

/// One parsed report field (a group of bits described by Usage /
/// Report Size / Report Count / Input).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HidField {
    pub usage_page: u16,
    pub usage_min: u16,
    pub usage_max: u16,
    /// Bit offset of this field within the report.
    pub bit_offset: u16,
    pub report_size: u8,
    pub report_count: u8,
    pub is_input: bool,
    pub is_variable: bool,
}

/// A parsed HID report descriptor: the fields, in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HidReportDescriptor {
    pub fields: Vec<HidField>,
    pub report_ids: Vec<u8>,
    /// Total input-report size in bytes (largest report id's size).
    pub input_size_bytes: usize,
}

impl HidReportDescriptor {
    /// Parse a report descriptor byte stream.
    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        let mut out = Self::default();
        let mut usage_page: u16 = 0;
        let mut usage_min: u16 = 0;
        let mut usage_max: u16 = 0;
        let mut report_size: u8 = 0;
        let mut report_count: u8 = 0;
        let mut bit_offset: u16 = 0;
        let mut i = 0;
        while i < bytes.len() {
            let prefix = bytes[i];
            i += 1;
            if prefix == 0xFE {
                // Long item: 1-byte size, 1-byte tag, then data.
                if i + 2 > bytes.len() {
                    return Err(UsbError::TooShort);
                }
                let size = bytes[i] as usize;
                i += 2 + size;
                continue;
            }
            let size_code = prefix & 0x03;
            let size = match size_code {
                0 => 0,
                1 => 1,
                2 => 2,
                _ => 4,
            };
            if i + size > bytes.len() {
                return Err(UsbError::TooShort);
            }
            let mut data: u32 = 0;
            for (j, b) in bytes[i..i + size].iter().enumerate() {
                data |= (*b as u32) << (j * 8);
            }
            i += size;
            let tag = (prefix >> 4) & 0x0F;
            let typ = (prefix >> 2) & 0x03;
            match (typ, tag) {
                // Global: Usage Page
                (1, 0) => usage_page = data as u16,
                // Global: Report Size
                (1, 7) => report_size = data as u8,
                // Global: Report ID
                (1, 8) => {
                    let report_id = data as u8;
                    if !out.report_ids.contains(&report_id) {
                        out.report_ids.push(report_id);
                    }
                    bit_offset = 0;
                }
                // Global: Report Count
                (1, 9) => report_count = data as u8,
                // Local: Usage
                (2, 0) => {
                    usage_min = data as u16;
                    usage_max = data as u16;
                }
                // Local: Usage Minimum / Maximum
                (2, 1) => usage_min = data as u16,
                (2, 2) => usage_max = data as u16,
                // Main: Input
                (0, 8) => {
                    let is_variable = data & 0x02 != 0;
                    out.fields.push(HidField {
                        usage_page,
                        usage_min,
                        usage_max,
                        bit_offset,
                        report_size,
                        report_count,
                        is_input: true,
                        is_variable,
                    });
                    bit_offset += (report_size as u16) * (report_count as u16);
                }
                // Main: Collection / End Collection / Output / Feature:
                // tracked only insofar as they reset nothing here.
                (0, 10) | (0, 12) | (0, 9) => {}
                _ => {}
            }
        }
        out.input_size_bytes = ((bit_offset as usize) + 7) / 8;
        Ok(out)
    }
}

/// A decoded 8-byte HID boot-protocol keyboard report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyboardReport {
    /// Modifier bitmap: bit 0 LCtrl, 1 LShift, 2 LAlt, 3 LGui,
    /// 4 RCtrl, 5 RShift, 6 RAlt, 7 RGui.
    pub modifiers: u8,
    /// Up to 6 simultaneous key usages (HID usage IDs).
    pub keys: [u8; 6],
}

impl KeyboardReport {
    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < 8 {
            return Err(UsbError::TooShort);
        }
        let mut keys = [0u8; 6];
        keys.copy_from_slice(&bytes[2..8]);
        Ok(Self { modifiers: bytes[0], keys })
    }

    pub fn shift(&self) -> bool {
        self.modifiers & 0x22 != 0
    }
    pub fn ctrl(&self) -> bool {
        self.modifiers & 0x11 != 0
    }
    pub fn alt(&self) -> bool {
        self.modifiers & 0x44 != 0
    }

    /// The first pressed key usage, if any.
    pub fn first_key(&self) -> Option<u8> {
        self.keys.iter().copied().find(|k| *k != 0)
    }

    /// Map a HID keyboard usage ID to ASCII (US layout), honouring
    /// shift. Returns `None` for non-printable usages.
    pub fn usage_to_ascii(usage: u8, shift: bool) -> Option<char> {
        // Letters a-z: usages 0x04..0x1D.
        if (0x04..=0x1D).contains(&usage) {
            let c = (b'a' + (usage - 0x04)) as char;
            return Some(if shift { c.to_ascii_uppercase() } else { c });
        }
        // Digits 1-9, 0: usages 0x1E..0x27.
        if (0x1E..=0x27).contains(&usage) {
            const PLAIN: &[u8; 10] = b"1234567890";
            const SHIFTED: &[u8; 10] = b"!@#$%^&*()";
            let idx = (usage - 0x1E) as usize;
            return Some(if shift { SHIFTED[idx] } else { PLAIN[idx] } as char);
        }
        Some(match usage {
            0x28 => '\n',
            0x2B => '\t',
            0x2C => ' ',
            0x2D => return Some(if shift { '_' } else { '-' }),
            0x2E => return Some(if shift { '{' } else { '[' }),
            0x2F => return Some(if shift { '}' } else { ']' }),
            0x30 => return Some(if shift { '|' } else { '\\' }),
            0x33 => return Some(if shift { ':' } else { ';' }),
            0x34 => return Some(if shift { '"' } else { '\'' }),
            0x35 => return Some(if shift { '~' } else { '`' }),
            0x36 => return Some(if shift { '<' } else { ',' }),
            0x37 => return Some(if shift { '>' } else { '.' }),
            0x38 => return Some(if shift { '?' } else { '/' }),
            _ => return None,
        })
    }

    /// ASCII characters for all pressed keys, in order.
    pub fn to_ascii(&self, out: &mut [u8]) -> usize {
        let mut n = 0;
        for k in self.keys {
            if k == 0 {
                continue;
            }
            if let Some(c) = Self::usage_to_ascii(k, self.shift()) {
                if n < out.len() {
                    out[n] = c as u8;
                    n += 1;
                }
            }
        }
        n
    }
}

/// A decoded HID boot-protocol mouse report (3+ bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseReport {
    pub buttons: u8,
    pub dx: i8,
    pub dy: i8,
    pub wheel: i8,
}

impl MouseReport {
    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < 3 {
            return Err(UsbError::TooShort);
        }
        Ok(Self {
            buttons: bytes[0],
            dx: bytes[1] as i8,
            dy: bytes[2] as i8,
            wheel: if bytes.len() > 3 { bytes[3] as i8 } else { 0 },
        })
    }

    pub fn left(&self) -> bool {
        self.buttons & 1 != 0
    }
    pub fn right(&self) -> bool {
        self.buttons & 2 != 0
    }
    pub fn middle(&self) -> bool {
        self.buttons & 4 != 0
    }
}

/// Convenience wrapper: parse a report descriptor once, then decode
/// reports against it.
pub struct HidParser {
    pub descriptor: HidReportDescriptor,
}

impl HidParser {
    pub fn new(bytes: &[u8]) -> Result<Self, UsbError> {
        Ok(Self { descriptor: HidReportDescriptor::parse(bytes)? })
    }

    pub fn keyboard(&self, report: &[u8]) -> Result<KeyboardReport, UsbError> {
        KeyboardReport::parse(report)
    }

    pub fn mouse(&self, report: &[u8]) -> Result<MouseReport, UsbError> {
        MouseReport::parse(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal boot-keyboard report descriptor (USB HID spec example).
    fn keyboard_descriptor() -> Vec<u8> {
        vec![
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x06, // Usage (Keyboard)
            0xA1, 0x01, // Collection (Application)
            0x05, 0x07, // Usage Page (Keyboard)
            0x19, 0xE0, // Usage Minimum (224)
            0x29, 0xE7, // Usage Maximum (231)
            0x15, 0x00, // Logical Minimum (0)
            0x25, 0x01, // Logical Maximum (1)
            0x75, 0x01, // Report Size (1)
            0x95, 0x08, // Report Count (8)
            0x81, 0x02, // Input (Data, Variable, Absolute) — modifiers
            0x95, 0x01, // Report Count (1)
            0x75, 0x08, // Report Size (8)
            0x81, 0x01, // Input (Constant) — reserved
            0x95, 0x06, // Report Count (6)
            0x75, 0x08, // Report Size (8)
            0x15, 0x00, // Logical Minimum (0)
            0x25, 0x65, // Logical Maximum (101)
            0x05, 0x07, // Usage Page (Keyboard)
            0x19, 0x00, // Usage Minimum (0)
            0x29, 0x65, // Usage Maximum (101)
            0x81, 0x00, // Input (Data, Array) — keys
            0xC0, // End Collection
        ]
    }

    #[test]
    fn report_descriptor_parses_fields() {
        let d = HidReportDescriptor::parse(&keyboard_descriptor()).unwrap();
        assert_eq!(d.fields.len(), 3);
        // Modifiers: 8 x 1-bit, variable.
        assert_eq!(d.fields[0].report_size, 1);
        assert_eq!(d.fields[0].report_count, 8);
        assert!(d.fields[0].is_variable);
        assert_eq!(d.fields[0].bit_offset, 0);
        // Keys: 6 x 8-bit at bit offset 16.
        assert_eq!(d.fields[2].report_size, 8);
        assert_eq!(d.fields[2].report_count, 6);
        assert_eq!(d.fields[2].bit_offset, 16);
        assert_eq!(d.input_size_bytes, 8);
    }

    #[test]
    fn report_descriptor_rejects_truncated_item() {
        // Usage Page claims 1 data byte but the stream ends.
        assert_eq!(HidReportDescriptor::parse(&[0x05]), Err(UsbError::TooShort));
    }

    #[test]
    fn keyboard_report_parses_and_maps_ascii() {
        // LShift + 'a' (usage 0x04).
        let r = KeyboardReport::parse(&[0x02, 0, 0x04, 0, 0, 0, 0, 0]).unwrap();
        assert!(r.shift());
        assert_eq!(r.first_key(), Some(0x04));
        let mut out = [0u8; 8];
        let n = r.to_ascii(&mut out);
        assert_eq!(n, 1);
        assert_eq!(out[0], b'A');
        // No shift: 'a'.
        let r = KeyboardReport::parse(&[0, 0, 0x04, 0, 0, 0, 0, 0]).unwrap();
        let mut out = [0u8; 8];
        let n = r.to_ascii(&mut out);
        assert_eq!(out[0], b'a');
        assert_eq!(n, 1);
    }

    #[test]
    fn keyboard_digits_and_shift_symbols() {
        assert_eq!(KeyboardReport::usage_to_ascii(0x1E, false), Some('1'));
        assert_eq!(KeyboardReport::usage_to_ascii(0x1E, true), Some('!'));
        assert_eq!(KeyboardReport::usage_to_ascii(0x27, false), Some('0'));
        assert_eq!(KeyboardReport::usage_to_ascii(0x27, true), Some(')'));
        assert_eq!(KeyboardReport::usage_to_ascii(0x28, false), Some('\n'));
        assert_eq!(KeyboardReport::usage_to_ascii(0x2C, false), Some(' '));
        assert_eq!(KeyboardReport::usage_to_ascii(0xE0, false), None); // LCtrl
    }

    #[test]
    fn keyboard_report_rejects_short() {
        assert_eq!(KeyboardReport::parse(&[0, 0, 0x04]), Err(UsbError::TooShort));
    }

    #[test]
    fn mouse_report_decodes_buttons_and_movement() {
        let m = MouseReport::parse(&[0x01, 0x05, 0xFB, 0x01]).unwrap();
        assert!(m.left());
        assert!(!m.right());
        assert_eq!(m.dx, 5);
        assert_eq!(m.dy, -5);
        assert_eq!(m.wheel, 1);
        let m = MouseReport::parse(&[0x02, 0, 0]).unwrap();
        assert!(m.right());
        assert_eq!(MouseReport::parse(&[0x01, 0]), Err(UsbError::TooShort));
    }

    #[test]
    fn hid_parser_round_trip() {
        let p = HidParser::new(&keyboard_descriptor()).unwrap();
        assert_eq!(p.descriptor.input_size_bytes, 8);
        let k = p.keyboard(&[0, 0, 0x05, 0, 0, 0, 0, 0]).unwrap(); // 'b'
        let mut out = [0u8; 8];
        assert_eq!(k.to_ascii(&mut out), 1);
        assert_eq!(out[0], b'b');
    }
}
