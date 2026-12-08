//! USB descriptor parsing and building (USB 2.0 spec, chapter 9).
//!
//! Every descriptor starts with `bLength` (total size) and
//! `bDescriptorType`. Layouts here are the spec layouts, little-endian.

use crate::UsbError;

/// Descriptor types (`bDescriptorType`).
pub mod dtype {
    pub const DEVICE: u8 = 0x01;
    pub const CONFIGURATION: u8 = 0x02;
    pub const STRING: u8 = 0x03;
    pub const INTERFACE: u8 = 0x04;
    pub const ENDPOINT: u8 = 0x05;
    pub const DEVICE_QUALIFIER: u8 = 0x06;
    pub const HID: u8 = 0x21;
    pub const HID_REPORT: u8 = 0x22;
}

/// USB class codes (`bDeviceClass` / `bInterfaceClass`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassCode {
    PerInterface,
    Audio,
    Communications,
    Hid,
    Physical,
    Image,
    Printer,
    MassStorage,
    Hub,
    Data,
    SmartCard,
    Video,
    Wireless,
    VendorSpecific,
    Unknown(u8),
}

impl ClassCode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0x00 => ClassCode::PerInterface,
            0x01 => ClassCode::Audio,
            0x02 => ClassCode::Communications,
            0x03 => ClassCode::Hid,
            0x05 => ClassCode::Physical,
            0x06 => ClassCode::Image,
            0x07 => ClassCode::Printer,
            0x08 => ClassCode::MassStorage,
            0x09 => ClassCode::Hub,
            0x0A => ClassCode::Data,
            0x0B => ClassCode::SmartCard,
            0x0E => ClassCode::Video,
            0xE0 => ClassCode::Wireless,
            0xFF => ClassCode::VendorSpecific,
            other => ClassCode::Unknown(other),
        }
    }
    pub fn as_u8(self) -> u8 {
        match self {
            ClassCode::PerInterface => 0x00,
            ClassCode::Audio => 0x01,
            ClassCode::Communications => 0x02,
            ClassCode::Hid => 0x03,
            ClassCode::Physical => 0x05,
            ClassCode::Image => 0x06,
            ClassCode::Printer => 0x07,
            ClassCode::MassStorage => 0x08,
            ClassCode::Hub => 0x09,
            ClassCode::Data => 0x0A,
            ClassCode::SmartCard => 0x0B,
            ClassCode::Video => 0x0E,
            ClassCode::Wireless => 0xE0,
            ClassCode::VendorSpecific => 0xFF,
            ClassCode::Unknown(v) => v,
        }
    }
}

/// USB 2.0 device descriptor — exactly 18 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceDescriptor {
    pub usb_version: u16,
    pub device_class: ClassCode,
    pub device_subclass: u8,
    pub device_protocol: u8,
    pub max_packet_size_0: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub device_version: u16,
    pub manufacturer_string: u8,
    pub product_string: u8,
    pub serial_string: u8,
    pub num_configurations: u8,
}

impl DeviceDescriptor {
    pub const LEN: usize = 18;

    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < Self::LEN {
            return Err(UsbError::TooShort);
        }
        if bytes[0] != Self::LEN as u8 || bytes[1] != dtype::DEVICE {
            return Err(UsbError::BadDescriptor);
        }
        let u16le = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
        Ok(Self {
            usb_version: u16le(2),
            device_class: ClassCode::from_u8(bytes[4]),
            device_subclass: bytes[5],
            device_protocol: bytes[6],
            max_packet_size_0: bytes[7],
            vendor_id: u16le(8),
            product_id: u16le(10),
            device_version: u16le(12),
            manufacturer_string: bytes[14],
            product_string: bytes[15],
            serial_string: bytes[16],
            num_configurations: bytes[17],
        })
    }

    /// Serialise back to the 18 wire bytes.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0] = Self::LEN as u8;
        b[1] = dtype::DEVICE;
        b[2..4].copy_from_slice(&self.usb_version.to_le_bytes());
        b[4] = self.device_class.as_u8();
        b[5] = self.device_subclass;
        b[6] = self.device_protocol;
        b[7] = self.max_packet_size_0;
        b[8..10].copy_from_slice(&self.vendor_id.to_le_bytes());
        b[10..12].copy_from_slice(&self.product_id.to_le_bytes());
        b[12..14].copy_from_slice(&self.device_version.to_le_bytes());
        b[14] = self.manufacturer_string;
        b[15] = self.product_string;
        b[16] = self.serial_string;
        b[17] = self.num_configurations;
        b
    }
}

/// USB configuration descriptor — 9-byte header; `total_length` covers
/// the interface and endpoint descriptors that follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigDescriptor {
    pub total_length: u16,
    pub num_interfaces: u8,
    pub configuration_value: u8,
    pub configuration_string: u8,
    pub attributes: u8,
    pub max_power_ma: u8,
}

impl ConfigDescriptor {
    pub const LEN: usize = 9;

    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < Self::LEN {
            return Err(UsbError::TooShort);
        }
        if bytes[0] != Self::LEN as u8 || bytes[1] != dtype::CONFIGURATION {
            return Err(UsbError::BadDescriptor);
        }
        Ok(Self {
            total_length: u16::from_le_bytes([bytes[2], bytes[3]]),
            num_interfaces: bytes[4],
            configuration_value: bytes[5],
            configuration_string: bytes[6],
            attributes: bytes[7],
            max_power_ma: bytes[8] * 2, // units of 2 mA (USB 2.0)
        })
    }
}

/// USB interface descriptor — 9 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceDescriptor {
    pub interface_number: u8,
    pub alternate_setting: u8,
    pub num_endpoints: u8,
    pub interface_class: ClassCode,
    pub interface_subclass: u8,
    pub interface_protocol: u8,
    pub interface_string: u8,
}

impl InterfaceDescriptor {
    pub const LEN: usize = 9;

    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < Self::LEN {
            return Err(UsbError::TooShort);
        }
        if bytes[0] != Self::LEN as u8 || bytes[1] != dtype::INTERFACE {
            return Err(UsbError::BadDescriptor);
        }
        Ok(Self {
            interface_number: bytes[2],
            alternate_setting: bytes[3],
            num_endpoints: bytes[4],
            interface_class: ClassCode::from_u8(bytes[5]),
            interface_subclass: bytes[6],
            interface_protocol: bytes[7],
            interface_string: bytes[8],
        })
    }

    /// True for a HID boot-protocol keyboard (class 3, subclass 1, proto 1)
    /// or mouse (proto 2).
    pub fn is_hid_keyboard(&self) -> bool {
        self.interface_class == ClassCode::Hid
            && self.interface_subclass == 1
            && self.interface_protocol == 1
    }
    pub fn is_hid_mouse(&self) -> bool {
        self.interface_class == ClassCode::Hid
            && self.interface_subclass == 1
            && self.interface_protocol == 2
    }
    /// True for Mass Storage, bulk-only transport (subclass 6, proto 0x50).
    pub fn is_mass_storage_bot(&self) -> bool {
        self.interface_class == ClassCode::MassStorage
            && self.interface_subclass == 6
            && self.interface_protocol == 0x50
    }
}

/// USB endpoint descriptor — 7 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointDescriptor {
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
    pub interval: u8,
}

impl EndpointDescriptor {
    pub const LEN: usize = 7;

    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < Self::LEN {
            return Err(UsbError::TooShort);
        }
        if bytes[0] != Self::LEN as u8 || bytes[1] != dtype::ENDPOINT {
            return Err(UsbError::BadDescriptor);
        }
        Ok(Self {
            address: bytes[2],
            attributes: bytes[3],
            max_packet_size: u16::from_le_bytes([bytes[4], bytes[5]]),
            interval: bytes[6],
        })
    }

    /// Endpoint number (bits 0..3).
    pub fn number(&self) -> u8 {
        self.address & 0x0F
    }
    /// True when this is an IN endpoint (bit 7 set).
    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }
    /// Transfer type: bits 0..1 of bmAttributes (0 control, 1 iso, 2 bulk, 3 interrupt).
    pub fn transfer_type(&self) -> u8 {
        self.attributes & 0x03
    }
    pub fn is_bulk(&self) -> bool {
        self.transfer_type() == 2
    }
    pub fn is_interrupt(&self) -> bool {
        self.transfer_type() == 3
    }
}

/// Decode a USB string descriptor (UTF-16LE) into ASCII bytes,
/// replacing non-ASCII code units with `?`. Returns the number of
/// bytes written to `out`.
pub fn decode_string_descriptor(bytes: &[u8], out: &mut [u8]) -> Result<usize, UsbError> {
    if bytes.len() < 2 || bytes[1] != dtype::STRING {
        return Err(UsbError::BadDescriptor);
    }
    let len = bytes[0] as usize;
    if len > bytes.len() || len < 2 || len % 2 != 0 {
        return Err(UsbError::BadDescriptor);
    }
    let nchars = (len - 2) / 2;
    if nchars > out.len() {
        return Err(UsbError::BufferTooSmall);
    }
    for i in 0..nchars {
        let unit = u16::from_le_bytes([bytes[2 + i * 2], bytes[3 + i * 2]]);
        out[i] = if (0x20..0x7F).contains(&unit) {
            unit as u8
        } else {
            b'?'
        };
    }
    Ok(nchars)
}

/// Walk a concatenated descriptor blob, calling `f` for each descriptor.
/// `f` receives (descriptor_type, descriptor_bytes). Stops on the first
/// error from `f`, or on a malformed descriptor.
pub fn walk_descriptors<F>(blob: &[u8], mut f: F) -> Result<(), UsbError>
where
    F: FnMut(u8, &[u8]) -> Result<(), UsbError>,
{
    let mut off = 0;
    while off < blob.len() {
        if off + 2 > blob.len() {
            return Err(UsbError::TooShort);
        }
        let len = blob[off] as usize;
        if len < 2 || off + len > blob.len() {
            return Err(UsbError::BadDescriptor);
        }
        f(blob[off + 1], &blob[off..off + len])?;
        off += len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_bytes() -> [u8; 18] {
        // USB 2.0, class 0 (per-interface), MPS 64, VID 0x1234, PID 0x5678.
        let mut b = [0u8; 18];
        b[0] = 18;
        b[1] = dtype::DEVICE;
        b[2] = 0x00;
        b[3] = 0x02;
        b[7] = 64;
        b[8] = 0x34;
        b[9] = 0x12;
        b[10] = 0x78;
        b[11] = 0x56;
        b[17] = 1;
        b
    }

    #[test]
    fn device_descriptor_round_trip() {
        let d = DeviceDescriptor::parse(&device_bytes()).unwrap();
        assert_eq!(d.usb_version, 0x0200);
        assert_eq!(d.vendor_id, 0x1234);
        assert_eq!(d.product_id, 0x5678);
        assert_eq!(d.max_packet_size_0, 64);
        assert_eq!(d.num_configurations, 1);
        assert_eq!(d.to_bytes(), device_bytes());
    }

    #[test]
    fn device_descriptor_rejects_bad() {
        assert_eq!(DeviceDescriptor::parse(&[0u8; 5]), Err(UsbError::TooShort));
        let mut b = device_bytes();
        b[1] = dtype::CONFIGURATION;
        assert_eq!(DeviceDescriptor::parse(&b), Err(UsbError::BadDescriptor));
        let mut b = device_bytes();
        b[0] = 9;
        assert_eq!(DeviceDescriptor::parse(&b), Err(UsbError::BadDescriptor));
    }

    #[test]
    fn config_descriptor_parses_power() {
        // total 32, 1 interface, value 1, attrs 0x80, max power 50 (=100 mA).
        let b = [9, 2, 32, 0, 1, 1, 0, 0x80, 50];
        let c = ConfigDescriptor::parse(&b).unwrap();
        assert_eq!(c.total_length, 32);
        assert_eq!(c.num_interfaces, 1);
        assert_eq!(c.max_power_ma, 100);
    }

    #[test]
    fn interface_class_detection() {
        let kbd = [9, 4, 0, 0, 1, 3, 1, 1, 0];
        let i = InterfaceDescriptor::parse(&kbd).unwrap();
        assert!(i.is_hid_keyboard());
        assert!(!i.is_hid_mouse());
        let ms = [9, 4, 0, 0, 2, 8, 6, 0x50, 0];
        let i = InterfaceDescriptor::parse(&ms).unwrap();
        assert!(i.is_mass_storage_bot());
    }

    #[test]
    fn endpoint_direction_and_type() {
        // IN bulk endpoint 1, MPS 512.
        let b = [7, 5, 0x81, 0x02, 0x00, 0x02, 0];
        let e = EndpointDescriptor::parse(&b).unwrap();
        assert!(e.is_in());
        assert_eq!(e.number(), 1);
        assert!(e.is_bulk());
        assert_eq!(e.max_packet_size, 512);
        let b = [7, 5, 0x02, 0x02, 0x00, 0x02, 0];
        let e = EndpointDescriptor::parse(&b).unwrap();
        assert!(!e.is_in());
    }

    #[test]
    fn string_descriptor_decodes_ascii() {
        // "Hi" in UTF-16LE: length 6, type 3, 'H', 'i'.
        let b = [6, 3, b'H', 0, b'i', 0];
        let mut out = [0u8; 8];
        let n = decode_string_descriptor(&b, &mut out).unwrap();
        assert_eq!(n, 2);
        assert_eq!(&out[..n], b"Hi");
    }

    #[test]
    fn string_descriptor_rejects_bad_type_and_small_buffer() {
        let b = [6, 2, b'H', 0, b'i', 0];
        let mut out = [0u8; 8];
        assert_eq!(decode_string_descriptor(&b, &mut out), Err(UsbError::BadDescriptor));
        let b = [6, 3, b'H', 0, b'i', 0];
        let mut out = [0u8; 1];
        assert_eq!(decode_string_descriptor(&b, &mut out), Err(UsbError::BufferTooSmall));
    }

    #[test]
    fn walk_descriptors_visits_each() {
        let blob: [u8; 25] = [
            9, 2, 25, 0, 1, 1, 0, 0x80, 50, // config
            9, 4, 0, 0, 1, 3, 1, 1, 0, // interface
            7, 5, 0x81, 0x03, 8, 0, 10, // endpoint
        ];
        let mut seen = [0u8; 3];
        let mut i = 0;
        walk_descriptors(&blob, |t, _| {
            seen[i] = t;
            i += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [dtype::CONFIGURATION, dtype::INTERFACE, dtype::ENDPOINT]);
        assert_eq!(i, 3);
    }

    #[test]
    fn walk_descriptors_rejects_truncated() {
        let blob = [9, 2, 25, 0, 1, 1, 0, 0x80]; // claims 9, has 8
        assert_eq!(walk_descriptors(&blob, |_, _| Ok(())), Err(UsbError::BadDescriptor));
    }
}
