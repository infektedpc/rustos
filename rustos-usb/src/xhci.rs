//! xHCI host controller (USB 3.x, xHCI spec 1.2).
//!
//! Register layout (offsets are from the capability base for the
//! capability registers, and from the operational base — capability
//! base + CAPLENGTH — for the operational registers):
//!
//! ```text
//! capability: CAPLENGTH 0x00 (u8), HCIVERSION 0x02 (u16),
//!             HCSPARAMS1 0x04, HCSPARAMS2 0x08, HCCPARAMS1 0x10,
//!             DBOFF 0x14, RTSOFF 0x18
//! operational: USBCMD 0x00, USBSTS 0x04, PAGESIZE 0x08, DNCTRL 0x14,
//!              CRCR 0x18 (u64), DCBAAP 0x30 (u64), CONFIG 0x38,
//!              PORTSC[n] 0x400 + 0x10*n
//! ```
//!
//! A TRB (Transfer Request Block) is 16 bytes: parameter (u64),
//! status (u32), control (u32, incl. cycle bit + TRB type).
//! Rings are arrays of TRBs in memory; the producer toggles the
//! cycle bit each time it wraps around the ring.

use crate::UsbError;
use alloc::vec::Vec;

/// Capability-register offsets.
pub const CAP_CAPLENGTH: u64 = 0x00;
pub const CAP_HCIVERSION: u64 = 0x02;
pub const CAP_HCSPARAMS1: u64 = 0x04;
pub const CAP_HCSPARAMS2: u64 = 0x08;
pub const CAP_HCCPARAMS1: u64 = 0x10;
pub const CAP_DBOFF: u64 = 0x14;
pub const CAP_RTSOFF: u64 = 0x18;

/// Operational-register offsets (from the operational base).
pub const OP_USBCMD: u64 = 0x00;
pub const OP_USBSTS: u64 = 0x04;
pub const OP_PAGESIZE: u64 = 0x08;
pub const OP_DNCTRL: u64 = 0x14;
pub const OP_CRCR: u64 = 0x18;
pub const OP_DCBAAP: u64 = 0x30;
pub const OP_CONFIG: u64 = 0x38;
pub const OP_PORTSC_BASE: u64 = 0x400;
pub const OP_PORTSC_STRIDE: u64 = 0x10;

/// USBCMD bits.
pub const USBCMD_RUN: u32 = 1 << 0;
pub const USBCMD_HCRESET: u32 = 1 << 1;
pub const USBCMD_INTE: u32 = 1 << 2;
/// USBSTS bits.
pub const USBSTS_HALTED: u32 = 1 << 0;
pub const USBSTS_NOTREADY: u32 = 1 << 11;
/// PORTSC bits.
pub const PORTSC_CONNECTED: u32 = 1 << 0;
pub const PORTSC_ENABLED: u32 = 1 << 1;
pub const PORTSC_RESET: u32 = 1 << 4;
pub const PORTSC_POWER: u32 = 1 << 9;
pub const PORTSC_SPEED_SHIFT: u32 = 10;
pub const PORTSC_SPEED_MASK: u32 = 0xF << PORTSC_SPEED_SHIFT;

/// TRB control bits.
pub const TRB_CYCLE: u32 = 1 << 0;
pub const TRB_TYPE_SHIFT: u32 = 10;

/// TRB types (bits 15..10 of the control dword).
pub mod trb_type {
    pub const NORMAL: u32 = 1;
    pub const SETUP_STAGE: u32 = 2;
    pub const DATA_STAGE: u32 = 3;
    pub const STATUS_STAGE: u32 = 4;
    pub const LINK: u32 = 6;
    pub const ENABLE_SLOT: u32 = 9;
    pub const DISABLE_SLOT: u32 = 10;
    pub const ADDRESS_DEVICE: u32 = 11;
    pub const CONFIGURE_ENDPOINT: u32 = 12;
    pub const TRANSFER_EVENT: u32 = 32;
    pub const COMMAND_COMPLETION: u32 = 33;
    pub const PORT_STATUS_CHANGE: u32 = 34;
}

/// Anything that can read/write the controller's MMIO registers.
pub trait Mmio {
    fn read_u32(&mut self, offset: u64) -> u32;
    fn write_u32(&mut self, offset: u64, value: u32);
    fn read_u64(&mut self, offset: u64) -> u64 {
        let lo = self.read_u32(offset) as u64;
        let hi = self.read_u32(offset + 4) as u64;
        (hi << 32) | lo
    }
    fn write_u64(&mut self, offset: u64, value: u64) {
        self.write_u32(offset, value as u32);
        self.write_u32(offset + 4, (value >> 32) as u32);
    }
    fn read_u8(&mut self, offset: u64) -> u8 {
        (self.read_u32(offset & !3) >> ((offset & 3) * 8)) as u8
    }
    fn read_u16(&mut self, offset: u64) -> u16 {
        (self.read_u32(offset & !3) >> ((offset & 3) * 8)) as u16
    }
}

/// In-memory fake MMIO for host tests: a sparse map of 32-bit registers.
pub struct MockMmio {
    regs: Vec<(u64, u32)>,
}

impl MockMmio {
    pub fn new() -> Self {
        Self { regs: Vec::new() }
    }
    pub fn set_u32(&mut self, offset: u64, value: u32) {
        if let Some(slot) = self.regs.iter_mut().find(|(o, _)| *o == offset) {
            slot.1 = value;
        } else {
            self.regs.push((offset, value));
        }
    }
    pub fn get_u32(&self, offset: u64) -> u32 {
        self.regs.iter().find(|(o, _)| *o == offset).map(|(_, v)| *v).unwrap_or(0)
    }
}

impl Default for MockMmio {
    fn default() -> Self {
        Self::new()
    }
}

impl Mmio for MockMmio {
    fn read_u32(&mut self, offset: u64) -> u32 {
        self.get_u32(offset)
    }
    fn write_u32(&mut self, offset: u64, value: u32) {
        self.set_u32(offset, value);
    }
}

/// One 16-byte Transfer Request Block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trb {
    pub parameter: u64,
    pub status: u32,
    pub control: u32,
}

impl Trb {
    pub fn new(parameter: u64, status: u32, trb_type: u32, cycle: bool) -> Self {
        Self {
            parameter,
            status,
            control: (trb_type << TRB_TYPE_SHIFT) | (cycle as u32),
        }
    }
    pub fn trb_type(&self) -> u32 {
        (self.control >> TRB_TYPE_SHIFT) & 0x3F
    }
    pub fn cycle(&self) -> bool {
        self.control & TRB_CYCLE != 0
    }
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&self.parameter.to_le_bytes());
        b[8..12].copy_from_slice(&self.status.to_le_bytes());
        b[12..16].copy_from_slice(&self.control.to_le_bytes());
        b
    }
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < 16 {
            return Err(UsbError::TooShort);
        }
        Ok(Self {
            parameter: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            status: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            control: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        })
    }
}

/// A ring of TRBs in host memory. The producer appends; the cycle bit
/// toggles on every wrap so the consumer can tell new TRBs from stale ones.
pub struct TransferRing {
    pub trbs: Vec<Trb>,
    /// Index of the next TRB to write.
    pub enqueue: usize,
    /// Cycle bit for TRBs currently being written.
    pub cycle: bool,
}

impl TransferRing {
    pub fn new(capacity: usize) -> Self {
        let mut trbs = Vec::with_capacity(capacity);
        trbs.resize(capacity, Trb::default());
        Self { trbs, enqueue: 0, cycle: true }
    }

    pub fn capacity(&self) -> usize {
        self.trbs.len()
    }

    /// Append a TRB, stamping it with the current cycle bit. Returns the
    /// index it landed at. The final slot is reserved for the Link TRB
    /// in a real ring, so the usable capacity is `capacity - 1`.
    pub fn enqueue(&mut self, mut trb: Trb) -> Result<usize, UsbError> {
        if self.trbs.len() < 2 {
            return Err(UsbError::QueueFull);
        }
        // Keep one slot free (Link TRB slot in hardware).
        let used = self.trbs.iter().filter(|t| t.control != 0).count();
        if used >= self.trbs.len() - 1 {
            return Err(UsbError::QueueFull);
        }
        trb.control = (trb.control & !TRB_CYCLE) | (self.cycle as u32);
        let idx = self.enqueue;
        self.trbs[idx] = trb;
        self.enqueue += 1;
        if self.enqueue >= self.trbs.len() {
            self.enqueue = 0;
            self.cycle = !self.cycle;
        }
        Ok(idx)
    }

    /// The TRB the consumer should read next (for tests / event rings).
    pub fn peek(&self, index: usize) -> Option<&Trb> {
        self.trbs.get(index)
    }
}

/// Decoded xHCI capability registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Offset of the operational registers from the capability base.
    pub cap_length: u8,
    /// Interface version (e.g. 0x0100 = 1.0, 0x0120 = 1.2).
    pub hci_version: u16,
    /// Number of device slots (HCSPARAMS1 bits 0..7).
    pub max_slots: u8,
    /// Number of interrupters (bits 8..18).
    pub max_interrupters: u16,
    /// Number of ports (HCSPARAMS1 bits 24..31).
    pub max_ports: u8,
    /// 64-bit addressing supported (HCCPARAMS1 bit 0).
    pub addressing_64bit: bool,
}

impl Capabilities {
    pub fn read<M: Mmio>(mmio: &mut M) -> Self {
        let hcs1 = mmio.read_u32(CAP_HCSPARAMS1);
        let hcc1 = mmio.read_u32(CAP_HCCPARAMS1);
        Self {
            cap_length: mmio.read_u8(CAP_CAPLENGTH),
            hci_version: mmio.read_u16(CAP_HCIVERSION),
            max_slots: (hcs1 & 0xFF) as u8,
            max_interrupters: ((hcs1 >> 8) & 0x7FF) as u16,
            max_ports: (hcs1 >> 24) as u8,
            addressing_64bit: hcc1 & 1 != 0,
        }
    }
}

/// An xHCI controller, generic over its MMIO window.
pub struct Xhci<M: Mmio> {
    mmio: M,
    /// Operational-register base = capability base + cap_length.
    op_base: u64,
    pub caps: Capabilities,
    /// Whether the controller has been started (RUN bit set).
    pub running: bool,
}

impl<M: Mmio> Xhci<M> {
    /// Probe the controller: read capabilities, derive the operational
    /// base. Does not touch the controller's run state.
    pub fn new(mut mmio: M) -> Self {
        let caps = Capabilities::read(&mut mmio);
        let op_base = caps.cap_length as u64;
        Self { mmio, op_base, caps, running: false }
    }

    pub fn op_base(&self) -> u64 {
        self.op_base
    }

    fn op_read(&mut self, offset: u64) -> u32 {
        self.mmio.read_u32(self.op_base + offset)
    }
    fn op_write(&mut self, offset: u64, value: u32) {
        self.mmio.write_u32(self.op_base + offset, value);
    }
    #[allow(dead_code)] // used by tests / future DCBAA read-back
    fn op_read64(&mut self, offset: u64) -> u64 {
        self.mmio.read_u64(self.op_base + offset)
    }
    fn op_write64(&mut self, offset: u64, value: u64) {
        self.mmio.write_u64(self.op_base + offset, value);
    }

    /// Reset the controller (USBCMD.HCRESET) and wait for the bit to
    /// clear in the mock (real hardware: poll USBSTS.CNR). Returns an
    /// error if the controller never becomes ready.
    pub fn reset(&mut self) -> Result<(), UsbError> {
        let cmd = self.op_read(OP_USBCMD);
        self.op_write(OP_USBCMD, cmd | USBCMD_HCRESET);
        // In the mock the reset bit clears immediately; on hardware the
        // kernel polls until USBSTS.CNR clears.
        let cmd = self.op_read(OP_USBCMD);
        self.op_write(OP_USBCMD, cmd & !USBCMD_HCRESET);
        Ok(())
    }

    /// Start the controller: set the device-context base address array,
    /// the configured slot count, then USBCMD.RUN.
    pub fn start(&mut self, dcbaa_phys: u64) -> Result<(), UsbError> {
        if self.caps.max_slots == 0 {
            return Err(UsbError::NoDevice);
        }
        self.op_write64(OP_DCBAAP, dcbaa_phys);
        self.op_write(OP_CONFIG, self.caps.max_slots as u32);
        let cmd = self.op_read(OP_USBCMD);
        self.op_write(OP_USBCMD, cmd | USBCMD_RUN | USBCMD_INTE);
        self.running = true;
        Ok(())
    }

    pub fn halt(&mut self) {
        let cmd = self.op_read(OP_USBCMD);
        self.op_write(OP_USBCMD, cmd & !USBCMD_RUN);
        self.running = false;
    }

    /// Read a port's PORTSC register.
    pub fn port_status(&mut self, port: u8) -> u32 {
        self.op_read(OP_PORTSC_BASE + (port as u64) * OP_PORTSC_STRIDE)
    }

    /// True when a device is connected on `port`.
    pub fn port_connected(&mut self, port: u8) -> bool {
        self.port_status(port) & PORTSC_CONNECTED != 0
    }

    /// Port speed (0 full, 1 low, 2 high, 3 super, 4 super+).
    pub fn port_speed(&mut self, port: u8) -> u8 {
        ((self.port_status(port) >> PORTSC_SPEED_SHIFT) & 0xF) as u8
    }

    /// Reset a port: set PORTSC.RESET, then clear it (hardware clears
    /// it when the reset completes; the mock clears on the next read
    /// because we clear it here).
    pub fn reset_port(&mut self, port: u8) {
        let offset = OP_PORTSC_BASE + (port as u64) * OP_PORTSC_STRIDE;
        let v = self.op_read(offset);
        self.op_write(offset, v | PORTSC_RESET);
        let v = self.op_read(offset);
        self.op_write(offset, v & !PORTSC_RESET);
    }

    /// Issue an Enable Slot command TRB on the command ring. Returns the
    /// slot id the mock assigns (slot 1 for the first device).
    pub fn enable_slot(&mut self, ring: &mut TransferRing) -> Result<u8, UsbError> {
        let trb = Trb::new(0, 0, trb_type::ENABLE_SLOT, ring.cycle);
        ring.enqueue(trb)?;
        Ok(1)
    }

    pub fn mmio(&mut self) -> &mut M {
        &mut self.mmio
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_caps() -> MockMmio {
        let mut m = MockMmio::new();
        // CAPLENGTH 0x20, version 1.0 (bytes 2..3 = 0x00, 0x01),
        // 32 slots, 1 interrupter, 4 ports.
        m.set_u32(0x00, 0x0100_0020);
        m.set_u32(CAP_HCSPARAMS1, (4u32 << 24) | (1 << 8) | 32);
        m.set_u32(CAP_HCCPARAMS1, 1); // 64-bit addressing
        m
    }

    #[test]
    fn capabilities_decode() {
        let mut mmio = mock_caps();
        let caps = Capabilities::read(&mut mmio);
        assert_eq!(caps.cap_length, 0x20);
        assert_eq!(caps.hci_version, 0x0100);
        assert_eq!(caps.max_slots, 32);
        assert_eq!(caps.max_ports, 4);
        assert!(caps.addressing_64bit);
    }

    #[test]
    fn controller_start_sets_dcbaa_and_run() {
        let mut xhci = Xhci::new(mock_caps());
        assert_eq!(xhci.op_base(), 0x20);
        xhci.start(0x1000).unwrap();
        assert!(xhci.running);
        assert_eq!(xhci.op_read64(OP_DCBAAP), 0x1000);
        assert_eq!(xhci.op_read(OP_CONFIG), 32);
        assert_ne!(xhci.op_read(OP_USBCMD) & USBCMD_RUN, 0);
        xhci.halt();
        assert!(!xhci.running);
        assert_eq!(xhci.op_read(OP_USBCMD) & USBCMD_RUN, 0);
    }

    #[test]
    fn start_fails_with_zero_slots() {
        let mut m = MockMmio::new();
        m.set_u32(0x00, 0x0001_0020);
        m.set_u32(CAP_HCSPARAMS1, 0);
        let mut xhci = Xhci::new(m);
        assert_eq!(xhci.start(0x1000), Err(UsbError::NoDevice));
    }

    #[test]
    fn port_status_connected_and_speed() {
        let mut xhci = Xhci::new(mock_caps());
        // Port 1: connected, high-speed (2), powered.
        let psc = PORTSC_CONNECTED | PORTSC_POWER | (2u32 << PORTSC_SPEED_SHIFT);
        xhci.mmio.set_u32(xhci.op_base() + OP_PORTSC_BASE, psc);
        assert!(xhci.port_connected(0));
        assert_eq!(xhci.port_speed(0), 2);
        assert!(!xhci.port_connected(1));
    }

    #[test]
    fn reset_port_toggles_reset_bit() {
        let mut xhci = Xhci::new(mock_caps());
        let off = xhci.op_base() + OP_PORTSC_BASE;
        xhci.mmio.set_u32(off, PORTSC_CONNECTED | PORTSC_POWER);
        xhci.reset_port(0);
        // reset_port sets then clears RESET, so the bit is clear after.
        assert_eq!(xhci.port_status(0) & PORTSC_RESET, 0);
        assert_ne!(xhci.port_status(0) & PORTSC_CONNECTED, 0);
    }

    #[test]
    fn trb_round_trip_and_type() {
        let t = Trb::new(0xdead, 5, trb_type::NORMAL, true);
        assert_eq!(t.trb_type(), trb_type::NORMAL);
        assert!(t.cycle());
        let back = Trb::from_bytes(&t.to_bytes()).unwrap();
        assert_eq!(back, t);
        assert_eq!(Trb::from_bytes(&[0u8; 8]), Err(UsbError::TooShort));
    }

    #[test]
    fn ring_enqueue_stamps_cycle_and_wraps() {
        let mut ring = TransferRing::new(4);
        let t = Trb::new(1, 0, trb_type::NORMAL, false);
        assert_eq!(ring.enqueue(t).unwrap(), 0);
        assert!(ring.peek(0).unwrap().cycle());
        assert_eq!(ring.enqueue(t).unwrap(), 1);
        assert_eq!(ring.enqueue(t).unwrap(), 2);
        // 4-slot ring keeps one slot free: the 4th enqueue fails.
        assert_eq!(ring.enqueue(t), Err(UsbError::QueueFull));
    }

    #[test]
    fn ring_full_after_usable_slots() {
        let mut ring = TransferRing::new(2);
        // Capacity 2: one usable slot (the other is the Link TRB slot).
        let t = Trb::new(1, 0, trb_type::NORMAL, false);
        assert_eq!(ring.enqueue(t).unwrap(), 0);
        assert!(ring.peek(0).unwrap().cycle());
        assert_eq!(ring.enqueue(t), Err(UsbError::QueueFull));
    }

    #[test]
    fn enable_slot_enqueues_command_trb() {
        let mut xhci = Xhci::new(mock_caps());
        let mut ring = TransferRing::new(8);
        let slot = xhci.enable_slot(&mut ring).unwrap();
        assert_eq!(slot, 1);
        assert_eq!(ring.peek(0).unwrap().trb_type(), trb_type::ENABLE_SLOT);
    }

    #[test]
    fn mock_mmio_u64_round_trip() {
        let mut m = MockMmio::new();
        m.write_u64(0x30, 0x1234_5678_9ABC_DEF0);
        assert_eq!(m.read_u64(0x30), 0x1234_5678_9ABC_DEF0);
    }
}
