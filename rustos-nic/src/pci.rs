//! PCI config-space access and device enumeration.
//!
//! Access mechanism #1 (the classic one): write a 32-bit address to
//! I/O port 0xCF8, read/write the data at 0xCFC:
//!
//! ```text
//! address = 0x8000_0000 | bus << 16 | device << 11 | function << 8 | (offset & 0xFC)
//! ```
//!
//! A read of a non-existent device returns 0xFFFF_FFFF (vendor 0xFFFF),
//! which is how enumeration detects empty slots.

use crate::ports::PortIo;
use alloc::vec::Vec;

/// PCI config address port.
pub const CONFIG_ADDRESS: u16 = 0xCF8;
/// PCI config data port.
pub const CONFIG_DATA: u16 = 0xCFC;

/// Offsets inside the 256-byte config header (type 0).
pub const OFF_VENDOR_ID: u8 = 0x00;
pub const OFF_DEVICE_ID: u8 = 0x02;
pub const OFF_COMMAND: u8 = 0x04;
pub const OFF_STATUS: u8 = 0x06;
pub const OFF_CLASS: u8 = 0x0B;
pub const OFF_SUBCLASS: u8 = 0x0A;
pub const OFF_HEADER_TYPE: u8 = 0x0E;
pub const OFF_BAR0: u8 = 0x10;
pub const OFF_CAP_PTR: u8 = 0x34;
pub const OFF_INTERRUPT_LINE: u8 = 0x3C;

/// Capability IDs.
pub const CAP_MSI: u8 = 0x05;
pub const CAP_MSIX: u8 = 0x11;
pub const CAP_POWER_MANAGEMENT: u8 = 0x01;
pub const CAP_PCIE: u8 = 0x10;

/// Vendor ID returned for a slot with no device.
pub const VENDOR_NONE: u16 = 0xFFFF;

/// A PCI bus/device/function address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PciAddress {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddress {
    pub const fn new(bus: u8, device: u8, function: u8) -> Self {
        Self { bus, device, function }
    }

    /// The 32-bit value written to 0xCF8 for a read at `offset`.
    /// Offset is forced to a dword boundary, per the spec.
    pub const fn config_address(&self, offset: u8) -> u32 {
        0x8000_0000
            | ((self.bus as u32) << 16)
            | ((self.device as u32) << 11)
            | ((self.function as u32) << 8)
            | ((offset as u32) & 0xFC)
    }
}

/// What kind of Base Address Register this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// Memory-mapped BAR (address is a physical address).
    Memory { prefetchable: bool, is_64bit: bool },
    /// I/O-port BAR.
    Io,
}

/// A decoded Base Address Register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    pub kind: BarKind,
    /// Base address (memory address, or I/O port base for I/O BARs).
    pub address: u64,
    /// Raw BAR value as read from config space.
    pub raw: u32,
}

impl Bar {
    /// Decode a BAR value. `high` is the following BAR dword, used
    /// only for 64-bit memory BARs. Returns `None` for an unimplemented
    /// BAR (raw == 0).
    pub fn decode(raw: u32, high: u32) -> Option<Bar> {
        if raw == 0 {
            return None;
        }
        if raw & 1 == 1 {
            // I/O BAR: address is bits 31..2.
            Some(Bar { kind: BarKind::Io, address: (raw & !0x3) as u64, raw })
        } else {
            let is_64bit = (raw >> 1) & 0x3 == 0x2;
            let prefetchable = (raw >> 3) & 1 == 1;
            let base = (raw & !0xF) as u64;
            let address = if is_64bit { base | ((high as u64) << 32) } else { base };
            Some(Bar {
                kind: BarKind::Memory { prefetchable, is_64bit },
                address,
                raw,
            })
        }
    }
}

/// A PCI device found by enumeration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciDevice {
    pub address: PciAddress,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub header_type: u8,
    /// Decoded BARs (BAR0..BAR5); `None` entries are unimplemented.
    pub bars: [Option<Bar>; 6],
    pub irq_line: u8,
    /// Capabilities-pointer offset (0 = no capability list).
    pub cap_ptr: u8,
}

/// Anything that can read/write PCI config space.
pub trait PciConfig {
    fn read_u32(&mut self, addr: PciAddress, offset: u8) -> u32;
    fn write_u32(&mut self, addr: PciAddress, offset: u8, value: u32);
    fn read_u16(&mut self, addr: PciAddress, offset: u8) -> u16 {
        let dword = self.read_u32(addr, offset & 0xFC);
        let shift = (offset & 0x2) * 8;
        ((dword >> shift) & 0xFFFF) as u16
    }
    fn read_u8(&mut self, addr: PciAddress, offset: u8) -> u8 {
        let dword = self.read_u32(addr, offset & 0xFC);
        let shift = (offset & 0x3) * 8;
        ((dword >> shift) & 0xFF) as u8
    }
    fn write_u16(&mut self, addr: PciAddress, offset: u8, value: u16) {
        let base = offset & 0xFC;
        let dword = self.read_u32(addr, base);
        let shift = (offset & 0x2) * 8;
        let mask = !(0xFFFFu32 << shift);
        self.write_u32(addr, base, (dword & mask) | ((value as u32) << shift));
    }
}

/// Config-space access via ports 0xCF8/0xCFC, generic over `PortIo`.
pub struct PciConfigSpace<P: PortIo> {
    ports: P,
}

impl<P: PortIo> PciConfigSpace<P> {
    pub fn new(ports: P) -> Self {
        Self { ports }
    }
    pub fn ports(&mut self) -> &mut P {
        &mut self.ports
    }
}

impl<P: PortIo> PciConfig for PciConfigSpace<P> {
    fn read_u32(&mut self, addr: PciAddress, offset: u8) -> u32 {
        self.ports.write_u32(CONFIG_ADDRESS, addr.config_address(offset));
        self.ports.read_u32(CONFIG_DATA)
    }
    fn write_u32(&mut self, addr: PciAddress, offset: u8, value: u32) {
        self.ports.write_u32(CONFIG_ADDRESS, addr.config_address(offset));
        self.ports.write_u32(CONFIG_DATA, value);
    }
}

/// Read one device's header. Returns `None` when no device is present
/// (vendor 0xFFFF).
pub fn read_device<C: PciConfig>(cfg: &mut C, addr: PciAddress) -> Option<PciDevice> {
    let vendor = cfg.read_u16(addr, OFF_VENDOR_ID);
    if vendor == VENDOR_NONE {
        return None;
    }
    let device = cfg.read_u16(addr, OFF_DEVICE_ID);
    let class = cfg.read_u8(addr, OFF_CLASS);
    let subclass = cfg.read_u8(addr, OFF_SUBCLASS);
    let header_type = cfg.read_u8(addr, OFF_HEADER_TYPE);
    let mut bars: [Option<Bar>; 6] = [None; 6];
    let mut i = 0;
    while i < 6 {
        let raw = cfg.read_u32(addr, OFF_BAR0 + (i as u8) * 4);
        if let Some(bar) = Bar::decode(raw, 0) {
            let is_64 = matches!(bar.kind, BarKind::Memory { is_64bit: true, .. });
            if is_64 && i + 1 < 6 {
                let high = cfg.read_u32(addr, OFF_BAR0 + ((i + 1) as u8) * 4);
                bars[i] = Bar::decode(raw, high);
                i += 2;
                continue;
            }
            bars[i] = Some(bar);
        }
        i += 1;
    }
    let irq_line = cfg.read_u8(addr, OFF_INTERRUPT_LINE);
    let status = cfg.read_u16(addr, OFF_STATUS);
    let cap_ptr = if status & 0x10 != 0 { cfg.read_u8(addr, OFF_CAP_PTR) } else { 0 };
    Some(PciDevice { address: addr, vendor, device, class, subclass, header_type, bars, irq_line, cap_ptr })
}

/// Walk the capability list of a device, returning the offset of the
/// first capability with the given `cap_id`, or `None`.
pub fn find_capability<C: PciConfig>(cfg: &mut C, dev: &PciDevice, cap_id: u8) -> Option<u8> {
    let mut ptr = dev.cap_ptr;
    let mut guard = 0;
    while ptr != 0 && guard < 64 {
        guard += 1;
        let id = cfg.read_u8(dev.address, ptr);
        if id == cap_id {
            return Some(ptr);
        }
        ptr = cfg.read_u8(dev.address, ptr + 1);
    }
    None
}

/// Enumerate bus 0 (the bus QEMU / a simple PC puts every device on).
/// Multi-function devices are probed on all 8 functions; single-function
/// devices only on function 0. Returns every device found.
pub fn enumerate_bus0<C: PciConfig>(cfg: &mut C) -> Vec<PciDevice> {
    let mut out = Vec::new();
    for device in 0..32u8 {
        let addr0 = PciAddress::new(0, device, 0);
        let Some(first) = read_device(cfg, addr0) else { continue };
        let multi = first.header_type & 0x80 != 0;
        out.push(first);
        if multi {
            for function in 1..8u8 {
                if let Some(dev) = read_device(cfg, PciAddress::new(0, device, function)) {
                    out.push(dev);
                }
            }
        }
    }
    out
}

/// In-memory fake PCI config space for host tests: a list of devices,
/// each with 64 config dwords (256 bytes).
pub struct MockPci {
    devices: Vec<(PciAddress, [u32; 64])>,
}

impl MockPci {
    pub fn new() -> Self {
        Self { devices: Vec::new() }
    }

    /// Add a device. `vendor`/`device` go in dword 0; `class`/`subclass`
    /// in dword 2; `header_type` in dword 3; `cap_ptr` in dword 13
    /// (offset 0x34) and `status` bit 4 (capability list) is set when
    /// `cap_ptr != 0`.
    pub fn add_device(
        &mut self,
        addr: PciAddress,
        vendor: u16,
        device: u16,
        class: u8,
        subclass: u8,
        header_type: u8,
    ) {
        let mut cfg = [0u32; 64];
        cfg[0] = ((device as u32) << 16) | vendor as u32;
        cfg[2] = ((class as u32) << 24) | ((subclass as u32) << 16);
        cfg[3] = (header_type as u32) << 16;
        self.devices.push((addr, cfg));
    }

    /// Set one config dword (index = offset / 4) for a device.
    pub fn set_dword(&mut self, addr: PciAddress, index: usize, value: u32) {
        if let Some((_, cfg)) = self.devices.iter_mut().find(|(a, _)| *a == addr) {
            if index < 64 {
                cfg[index] = value;
            }
        }
    }

    /// Set a BAR (index 0..6) on a device.
    pub fn set_bar(&mut self, addr: PciAddress, index: usize, raw: u32) {
        self.set_dword(addr, 4 + index, raw);
    }

    /// Install a capability at `ptr` (offset in bytes): byte 0 = cap id,
    /// byte 1 = next pointer.
    pub fn add_capability(&mut self, addr: PciAddress, ptr: u8, cap_id: u8, next: u8) {
        let idx = (ptr / 4) as usize;
        let shift = (ptr % 4) * 8;
        let value = ((cap_id as u32) | ((next as u32) << 8)) << shift;
        let cur = self.read_dword(addr, idx);
        self.set_dword(addr, idx, cur | value);
        // Point the device at the capability list (first cap only).
        let dword13 = self.read_dword(addr, 13);
        if dword13 & 0xFF == 0 {
            self.set_dword(addr, 13, (dword13 & !0xFF) | ptr as u32);
        }
        let dword1 = self.read_dword(addr, 1);
        self.set_dword(addr, 1, dword1 | 0x10_0000); // status bit 4
    }

    fn read_dword(&self, addr: PciAddress, index: usize) -> u32 {
        self.devices
            .iter()
            .find(|(a, _)| *a == addr)
            .map(|(_, cfg)| cfg.get(index).copied().unwrap_or(0xFFFF_FFFF))
            .unwrap_or(0xFFFF_FFFF)
    }
}

impl Default for MockPci {
    fn default() -> Self {
        Self::new()
    }
}

impl PciConfig for MockPci {
    fn read_u32(&mut self, addr: PciAddress, offset: u8) -> u32 {
        self.read_dword(addr, (offset / 4) as usize)
    }
    fn write_u32(&mut self, addr: PciAddress, offset: u8, value: u32) {
        self.set_dword(addr, (offset / 4) as usize, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::MockPorts;

    #[test]
    fn config_address_encoding() {
        let addr = PciAddress::new(0, 3, 0);
        // 0x8000_0000 | dev 3 << 11 | offset 0x10.
        assert_eq!(addr.config_address(0x10), 0x8000_1810);
        // Offset is forced to a dword boundary.
        assert_eq!(addr.config_address(0x11), 0x8000_1810);
        let addr = PciAddress::new(1, 0, 2);
        assert_eq!(addr.config_address(0x00), 0x8001_0200);
    }

    #[test]
    fn config_space_writes_address_then_reads_data() {
        let mut ports = MockPorts::new();
        ports.set_u32(CONFIG_DATA, 0x8086_100E);
        let mut cfg = PciConfigSpace::new(ports);
        let addr = PciAddress::new(0, 3, 0);
        let v = cfg.read_u32(addr, 0x00);
        assert_eq!(v, 0x8086_100E);
        let mut vals = [0u32; 4];
        let n = cfg.ports().u32s_written_to(CONFIG_ADDRESS, &mut vals);
        assert_eq!(n, 1);
        assert_eq!(vals[0], addr.config_address(0x00));
    }

    #[test]
    fn bar_decode_memory_io_and_64bit() {
        // 32-bit memory BAR, prefetchable.
        let bar = Bar::decode(0xFEB0_0008, 0).unwrap();
        assert_eq!(bar.address, 0xFEB0_0000);
        assert_eq!(bar.kind, BarKind::Memory { prefetchable: true, is_64bit: false });
        // 64-bit memory BAR: low dword type 0b10, high dword extends it.
        let bar = Bar::decode(0x0000_0004, 0x0000_0001).unwrap();
        assert_eq!(bar.address, 0x1_0000_0000);
        assert_eq!(bar.kind, BarKind::Memory { prefetchable: false, is_64bit: true });
        // I/O BAR.
        let bar = Bar::decode(0x0000_C001, 0).unwrap();
        assert_eq!(bar.kind, BarKind::Io);
        assert_eq!(bar.address, 0xC000);
        assert_eq!(Bar::decode(0, 0), None);
    }

    #[test]
    fn enumerate_finds_devices_and_skips_empty_slots() {
        let mut mock = MockPci::new();
        // e1000 at 0:3.0, virtio-net at 0:4.0.
        mock.add_device(PciAddress::new(0, 3, 0), 0x8086, 0x100E, 0x02, 0x00, 0x00);
        mock.set_bar(PciAddress::new(0, 3, 0), 0, 0xFEB0_0000);
        mock.add_device(PciAddress::new(0, 4, 0), 0x1AF4, 0x1000, 0x02, 0x00, 0x00);
        let devs = enumerate_bus0(&mut mock);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].vendor, 0x8086);
        assert_eq!(devs[0].device, 0x100E);
        assert_eq!(devs[0].class, 0x02); // network controller
        assert_eq!(devs[0].bars[0].unwrap().address, 0xFEB0_0000);
        assert_eq!(devs[1].vendor, 0x1AF4);
    }

    #[test]
    fn read_device_returns_none_for_empty_slot() {
        let mut mock = MockPci::new();
        assert!(read_device(&mut mock, PciAddress::new(0, 7, 0)).is_none());
    }

    #[test]
    fn multifunction_device_probes_all_functions() {
        let mut mock = MockPci::new();
        mock.add_device(PciAddress::new(0, 5, 0), 0x8086, 0x100E, 0x02, 0x00, 0x80);
        mock.add_device(PciAddress::new(0, 5, 1), 0x8086, 0x100F, 0x02, 0x00, 0x00);
        let devs = enumerate_bus0(&mut mock);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[1].device, 0x100F);
    }

    #[test]
    fn capability_walk_finds_msi() {
        let mut mock = MockPci::new();
        let addr = PciAddress::new(0, 3, 0);
        mock.add_device(addr, 0x8086, 0x100E, 0x02, 0x00, 0x00);
        mock.add_capability(addr, 0x50, CAP_POWER_MANAGEMENT, 0x60);
        mock.add_capability(addr, 0x60, CAP_MSI, 0x00);
        let dev = read_device(&mut mock, addr).unwrap();
        assert_eq!(find_capability(&mut mock, &dev, CAP_MSI), Some(0x60));
        assert_eq!(find_capability(&mut mock, &dev, CAP_MSIX), None);
        assert_eq!(find_capability(&mut mock, &dev, CAP_POWER_MANAGEMENT), Some(0x50));
    }
}
