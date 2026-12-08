//! Port I/O abstraction + mock ports for host testing.
//!
//! Same contract as `rustos-drivers::ports` / `rustos-interrupts::ports`
//! (kept self-contained so this crate has no sibling dependency), plus
//! 32-bit access, which PCI config space needs (ports 0xCF8/0xCFC).
//! Drivers are generic over `PortIo`; host tests use `MockPorts`,
//! a kernel uses `RealPorts`.

/// Byte-wide x86 I/O-port access, with 16- and 32-bit helpers.
pub trait PortIo {
    fn read_u8(&mut self, port: u16) -> u8;
    fn write_u8(&mut self, port: u16, value: u8);
    fn read_u16(&mut self, port: u16) -> u16 {
        let lo = self.read_u8(port) as u16;
        let hi = self.read_u8(port + 1) as u16;
        (hi << 8) | lo
    }
    fn write_u16(&mut self, port: u16, value: u16) {
        self.write_u8(port, value as u8);
        self.write_u8(port + 1, (value >> 8) as u8);
    }
    fn read_u32(&mut self, port: u16) -> u32 {
        let lo = self.read_u16(port) as u32;
        let hi = self.read_u16(port + 2) as u32;
        (hi << 16) | lo
    }
    fn write_u32(&mut self, port: u16, value: u32) {
        self.write_u16(port, value as u16);
        self.write_u16(port + 2, (value >> 16) as u16);
    }
}

/// In-memory fake ports for host tests. Covers ports 0x0000..=0x0FFF,
/// which includes the PICs, PIT, and the PCI config ports 0xCF8/0xCFC.
/// Every write is appended to a log so tests can assert exactly what
/// a driver emitted.
pub struct MockPorts {
    regs: [u8; 4096],
    write_log: [(u16, u8); 1024],
    write_log_len: usize,
}

impl MockPorts {
    pub fn new() -> Self {
        Self { regs: [0; 4096], write_log: [(0, 0); 1024], write_log_len: 0 }
    }
    /// Preset a port's read value.
    pub fn set(&mut self, port: u16, value: u8) {
        if (port as usize) < self.regs.len() {
            self.regs[port as usize] = value;
        }
    }
    /// Preset a 32-bit value at `port` (little-endian bytes).
    pub fn set_u32(&mut self, port: u16, value: u32) {
        for i in 0..4 {
            self.set(port + i as u16, (value >> (i * 8)) as u8);
        }
    }
    pub fn get(&self, port: u16) -> u8 {
        if (port as usize) < self.regs.len() {
            self.regs[port as usize]
        } else {
            0
        }
    }
    pub fn write_log_len(&self) -> usize {
        self.write_log_len
    }
    pub fn write_log_entry(&self, i: usize) -> Option<(u16, u8)> {
        if i < self.write_log_len {
            Some(self.write_log[i])
        } else {
            None
        }
    }
    /// Bytes written to `port`, in order.
    pub fn bytes_written_to(&self, port: u16, out: &mut [u8]) -> usize {
        let mut n = 0;
        for i in 0..self.write_log_len {
            if self.write_log[i].0 == port && n < out.len() {
                out[n] = self.write_log[i].1;
                n += 1;
            }
        }
        n
    }
    /// 32-bit values written to `port` (reassembled from the byte
    /// writes to `port`..`port+3` — a u32 write logs one byte per
    /// sub-port, in order).
    pub fn u32s_written_to(&self, port: u16, out: &mut [u32]) -> usize {
        let mut per_byte: [[u8; 16]; 4] = [[0; 16]; 4];
        let mut counts = [0usize; 4];
        for i in 0..4 {
            counts[i] = self.bytes_written_to(port + i as u16, &mut per_byte[i]);
        }
        let n = *counts.iter().min().unwrap_or(&0);
        let n = n.min(out.len());
        for i in 0..n {
            out[i] = u32::from_le_bytes([
                per_byte[0][i],
                per_byte[1][i],
                per_byte[2][i],
                per_byte[3][i],
            ]);
        }
        n
    }
    /// Did the driver write `value` to `port` at any point?
    pub fn wrote(&self, port: u16, value: u8) -> bool {
        (0..self.write_log_len).any(|i| self.write_log[i] == (port, value))
    }
    /// How many times was `value` written to `port`?
    pub fn write_count(&self, port: u16, value: u8) -> usize {
        (0..self.write_log_len).filter(|&i| self.write_log[i] == (port, value)).count()
    }
}

impl Default for MockPorts {
    fn default() -> Self {
        Self::new()
    }
}

impl PortIo for MockPorts {
    fn read_u8(&mut self, port: u16) -> u8 {
        self.get(port)
    }
    fn write_u8(&mut self, port: u16, value: u8) {
        if (port as usize) < self.regs.len() {
            self.regs[port as usize] = value;
        }
        if self.write_log_len < self.write_log.len() {
            self.write_log[self.write_log_len] = (port, value);
            self.write_log_len += 1;
        }
    }
}

/// Real x86_64 port I/O via `in`/`out`. Only on x86_64.
#[cfg(target_arch = "x86_64")]
pub struct RealPorts;

#[cfg(target_arch = "x86_64")]
impl PortIo for RealPorts {
    fn read_u8(&mut self, port: u16) -> u8 {
        let value: u8;
        unsafe {
            core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
        }
        value
    }
    fn write_u8(&mut self, port: u16, value: u8) {
        unsafe {
            core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_ports_roundtrip_and_log() {
        let mut m = MockPorts::new();
        m.write_u8(0x3f8, b'A');
        assert_eq!(m.read_u8(0x3f8), b'A');
        assert!(m.wrote(0x3f8, b'A'));
        assert!(!m.wrote(0x3f8, b'B'));
        assert_eq!(m.write_count(0x3f8, b'A'), 1);
        let mut out = [0u8; 4];
        assert_eq!(m.bytes_written_to(0x3f8, &mut out), 1);
    }

    #[test]
    fn u32_access_covers_pci_ports() {
        let mut m = MockPorts::new();
        // PCI config address port is 0xCF8 — above the 0x3FF range of
        // the drivers/interrupts mocks, inside this crate's 0xFFF range.
        m.write_u32(0xCF8, 0x8000_1000);
        assert_eq!(m.read_u32(0xCF8), 0x8000_1000);
        m.set_u32(0xCFC, 0x8086_100E);
        assert_eq!(m.read_u32(0xCFC), 0x8086_100E);
        let mut vals = [0u32; 4];
        assert_eq!(m.u32s_written_to(0xCF8, &mut vals), 1);
        assert_eq!(vals[0], 0x8000_1000);
    }
}
