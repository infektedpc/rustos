//! UART 16550 serial driver (COM1 0x3F8, COM2 0x2F8).
//! Register offsets from the base port:
//! 0 RBR/THR, 1 IER, 2 IIR/FCR, 3 LCR, 4 MCR, 5 LSR, 6 MSR, 7 SCR.
//! Baud divisor = 115200 / baud (divisor 1 = 115200, 12 = 9600).

use crate::ports::PortIo;

pub const COM1: u16 = 0x3F8;
pub const COM2: u16 = 0x2F8;
pub const COM3: u16 = 0x3E8;
pub const COM4: u16 = 0x2E8;

const RBR_THR: u16 = 0;
const IER: u16 = 1;
const FCR: u16 = 2;
const LCR: u16 = 3;
const MCR: u16 = 4;
const LSR: u16 = 5;

const LSR_DATA_READY: u8 = 1 << 0;
const LSR_TRANSMIT_EMPTY: u8 = 1 << 5;

/// Divisor for a baud rate at the 1.8432 MHz UART clock.
pub const fn divisor_for_baud(baud: u32) -> u16 {
    if baud == 0 { return 1; }
    let d = 115_200u32 / baud;
    if d == 0 { 1 } else if d > 0xFFFF { 0xFFFF } else { d as u16 }
}

pub struct SerialPort<P: PortIo> {
    base: u16,
    io: P,
}

impl<P: PortIo> SerialPort<P> {
    pub fn new(base: u16, io: P) -> Self { Self { base, io } }
    pub fn base(&self) -> u16 { self.base }
    pub fn into_inner(self) -> P { self.io }
    pub fn io_mut(&mut self) -> &mut P { &mut self.io }

    fn reg(&self, offset: u16) -> u16 { self.base + offset }

    /// Initialise: 8 data bits, no parity, 1 stop bit, FIFO on, DTR/RTS.
    pub fn init(&mut self, baud: u32) {
        let divisor = divisor_for_baud(baud);
        self.io.write_u8(self.reg(LCR), 0x80); // DLAB on
        self.io.write_u8(self.reg(RBR_THR), (divisor & 0xFF) as u8);
        self.io.write_u8(self.reg(IER), (divisor >> 8) as u8);
        self.io.write_u8(self.reg(LCR), 0x03); // 8N1, DLAB off
        self.io.write_u8(self.reg(FCR), 0xC7); // FIFO enable, 14-byte trigger
        self.io.write_u8(self.reg(MCR), 0x0B); // DTR + RTS + OUT2
    }

    pub fn is_transmit_empty(&mut self) -> bool {
        self.io.read_u8(self.reg(LSR)) & LSR_TRANSMIT_EMPTY != 0
    }
    pub fn is_data_ready(&mut self) -> bool {
        self.io.read_u8(self.reg(LSR)) & LSR_DATA_READY != 0
    }

    /// Write one byte, waiting (bounded spin) for the transmitter to empty.
    pub fn write_byte(&mut self, byte: u8) {
        for _ in 0..100_000 {
            if self.is_transmit_empty() { break; }
        }
        self.io.write_u8(self.reg(RBR_THR), byte);
    }

    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() { self.write_byte(b); }
    }
    pub fn write_bytes(&mut self, data: &[u8]) {
        for &b in data { self.write_byte(b); }
    }

    /// Read one byte if data is ready, else `None`.
    pub fn try_read_byte(&mut self) -> Option<u8> {
        if self.is_data_ready() { Some(self.io.read_u8(self.reg(RBR_THR))) } else { None }
    }
}

impl<P: PortIo> core::fmt::Write for SerialPort<P> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write_str(s);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::MockPorts;
    #[test]
    fn divisor_table() {
        assert_eq!(divisor_for_baud(115200), 1);
        assert_eq!(divisor_for_baud(9600), 12);
        assert_eq!(divisor_for_baud(38400), 3);
        assert_eq!(divisor_for_baud(0), 1);
    }
    #[test]
    fn init_programs_registers() {
        let mut uart = SerialPort::new(COM1, MockPorts::new());
        uart.init(9600);
        let io = uart.io_mut();
        // Final LCR is 0x03 (8N1); divisor 12 = 0x000C was written while DLAB on.
        assert_eq!(io.get(COM1 + LCR), 0x03);
        assert_eq!(io.get(COM1 + FCR), 0xC7);
        assert_eq!(io.get(COM1 + MCR), 0x0B);
        assert!(io.wrote(COM1 + LCR, 0x80)); // DLAB set first
        assert!(io.wrote(COM1 + RBR_THR, 12)); // divisor low byte
    }
    #[test]
    fn write_str_emits_bytes_on_thr() {
        let mut uart = SerialPort::new(COM1, MockPorts::new());
        uart.init(115200);
        uart.write_str("OK");
        let mut out = [0u8; 8];
        // Bytes are written to THR (COM1+0); the divisor low byte (1) was
        // also written there during init, so filter to the tail.
        let n = uart.io_mut().bytes_written_to(COM1 + RBR_THR, &mut out);
        assert!(n >= 2);
        assert_eq!(&out[n - 2..n], b"OK");
    }
    #[test]
    fn try_read_byte_only_when_ready() {
        let mut uart = SerialPort::new(COM1, MockPorts::new());
        assert_eq!(uart.try_read_byte(), None);
        uart.io_mut().set(COM1 + LSR, LSR_DATA_READY);
        uart.io_mut().set(COM1 + RBR_THR, b'X');
        assert_eq!(uart.try_read_byte(), Some(b'X'));
    }
}
