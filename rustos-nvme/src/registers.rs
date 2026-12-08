//! NVMe controller registers (NVMe base spec 1.4, section 3.1).
//!
//! Register offsets are from the start of the controller's MMIO BAR
//! (BAR0). All registers are little-endian. The `Mmio` trait abstracts
//! the actual MMIO access so host tests can use `MockMmio` (an
//! in-memory byte array) instead of real hardware.

use alloc::vec::Vec;

/// Controller Capabilities (CAP), offset 0x00, 64-bit.
pub const REG_CAP: u64 = 0x00;
/// Version (VS), offset 0x08, 32-bit. 0x00010400 = spec 1.4.
pub const REG_VERSION: u64 = 0x08;
/// Interrupt Mask Set (INTMS), offset 0x0C.
pub const REG_INTMS: u64 = 0x0C;
/// Interrupt Mask Clear (INTMC), offset 0x10.
pub const REG_INTMC: u64 = 0x10;
/// Controller Configuration (CC), offset 0x14, 32-bit.
pub const REG_CC: u64 = 0x14;
/// Controller Status (CSTS), offset 0x1C, 32-bit.
pub const REG_CSTS: u64 = 0x1C;
/// NVM Subsystem Reset (NSSR), offset 0x20.
pub const REG_NSSR: u64 = 0x20;
/// Admin Queue Attributes (AQA), offset 0x24, 32-bit.
pub const REG_AQA: u64 = 0x24;
/// Admin Submission Queue Base Address (ASQ), offset 0x28, 64-bit.
pub const REG_ASQ: u64 = 0x28;
/// Admin Completion Queue Base Address (ACQ), offset 0x30, 64-bit.
pub const REG_ACQ: u64 = 0x30;
/// Controller Memory Buffer Location (CMBLOC), offset 0x38.
pub const REG_CMBLOC: u64 = 0x38;
/// Controller Memory Buffer Size (CMBSZ), offset 0x3C.
pub const REG_CMBSZ: u64 = 0x3C;

/// Doorbell registers start at offset 0x1000. SQ doorbell for queue
/// `q` is at `0x1000 + (2*q) * (4 << stride)`; CQ doorbell at
/// `0x1000 + (2*q + 1) * (4 << stride)`.
pub const DOORBELL_BASE: u64 = 0x1000;

/// CC.EN — controller enable.
pub const CC_EN: u32 = 1 << 0;
/// CC.CSS — I/O command set selected: 0 = NVM command set.
pub const CC_CSS_NVM: u32 = 0 << 4;
/// CC.MPS — memory page size: 0 = 4 KiB pages.
pub const CC_MPS_4K: u32 = 0 << 7;

/// CSTS.RDY — controller ready.
pub const CSTS_RDY: u32 = 1 << 0;
/// CSTS.CFS — controller fatal status.
pub const CSTS_CFS: u32 = 1 << 1;
/// CSTS.SHST — shutdown status, bits 3:2 (0 = normal).
pub const CSTS_SHST_MASK: u32 = 0b11 << 2;

/// Decoded Controller Capabilities (CAP register).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Maximum queue entries supported (MQES field + 1).
    pub max_queue_entries: u16,
    /// Contiguous Queues Required (CQR): queues must be physically
    /// contiguous.
    pub contiguous_queues_required: bool,
    /// Timeout (TO field): worst-case time, in milliseconds, for the
    /// controller to become ready after CC.EN is set (TO * 500 ms).
    pub timeout_ms: u32,
    /// Doorbell stride (DSTRD): doorbells are spaced `(4 << stride)`
    /// bytes apart.
    pub doorbell_stride: u8,
    /// Minimum memory page size, as a power-of-two exponent (0 = 4 KiB).
    pub mps_min: u8,
    /// Maximum memory page size, as a power-of-two exponent.
    pub mps_max: u8,
    /// NVM command set supported (CSS bit 0).
    pub css_nvm: bool,
}

impl Capabilities {
    /// Parse a raw 64-bit CAP value.
    pub fn parse(cap: u64) -> Self {
        Self {
            max_queue_entries: ((cap & 0xFFFF) as u16).wrapping_add(1),
            contiguous_queues_required: (cap >> 16) & 1 != 0,
            timeout_ms: (((cap >> 24) & 0xFF) as u32) * 500,
            doorbell_stride: ((cap >> 32) & 0xF) as u8,
            mps_min: ((cap >> 48) & 0xF) as u8,
            mps_max: ((cap >> 52) & 0xF) as u8,
            css_nvm: (cap >> 37) & 1 != 0,
        }
    }

    /// Byte offset of a queue's doorbell register, relative to the
    /// MMIO base. `is_cq` selects the completion-queue doorbell.
    pub fn doorbell_offset(&self, queue_id: u16, is_cq: bool) -> u64 {
        let stride = 4u64 << self.doorbell_stride;
        DOORBELL_BASE + (2 * queue_id as u64 + is_cq as u64) * stride
    }
}

/// Build a Controller Configuration (CC) value. Entry sizes are
/// encoded as log2 of the entry size in bytes: 6 = 64-byte SQ entries,
/// 4 = 16-byte CQ entries.
pub fn build_cc(enable: bool, io_sq_entry_size_log2: u8, io_cq_entry_size_log2: u8) -> u32 {
    let mut cc = CC_CSS_NVM | CC_MPS_4K;
    if enable {
        cc |= CC_EN;
    }
    cc |= ((io_sq_entry_size_log2 as u32) & 0xF) << 16;
    cc |= ((io_cq_entry_size_log2 as u32) & 0xF) << 20;
    cc
}

/// Anything that can read/write the controller's MMIO registers.
/// Real hardware uses volatile MMIO; tests use `MockMmio`.
pub trait Mmio {
    fn read_u32(&self, offset: u64) -> u32;
    fn read_u64(&self, offset: u64) -> u64;
    fn write_u32(&mut self, offset: u64, value: u32);
    fn write_u64(&mut self, offset: u64, value: u64);
}

/// In-memory fake MMIO for host tests: a byte array plus a log of
/// every 32-bit write (so tests can assert doorbell rings).
#[derive(Debug, Clone)]
pub struct MockMmio {
    mem: Vec<u8>,
    /// (offset, value) for every `write_u32`, in order.
    pub writes_u32: Vec<(u64, u32)>,
}

impl MockMmio {
    pub fn new(size: usize) -> Self {
        Self { mem: alloc::vec![0u8; size], writes_u32: Vec::new() }
    }

    /// Write raw bytes (used by tests to preset a register).
    pub fn set_bytes(&mut self, offset: u64, bytes: &[u8]) {
        let start = offset as usize;
        if start + bytes.len() <= self.mem.len() {
            self.mem[start..start + bytes.len()].copy_from_slice(bytes);
        }
    }

    pub fn set_u32(&mut self, offset: u64, value: u32) {
        self.set_bytes(offset, &value.to_le_bytes());
    }

    pub fn set_u64(&mut self, offset: u64, value: u64) {
        self.set_bytes(offset, &value.to_le_bytes());
    }

    /// The most recent value written to `offset`, if any.
    pub fn last_write_u32(&self, offset: u64) -> Option<u32> {
        self.writes_u32.iter().rev().find(|(o, _)| *o == offset).map(|(_, v)| *v)
    }
}

impl Mmio for MockMmio {
    fn read_u32(&self, offset: u64) -> u32 {
        let o = offset as usize;
        if o + 4 > self.mem.len() {
            return 0;
        }
        u32::from_le_bytes(self.mem[o..o + 4].try_into().unwrap())
    }

    fn read_u64(&self, offset: u64) -> u64 {
        let o = offset as usize;
        if o + 8 > self.mem.len() {
            return 0;
        }
        u64::from_le_bytes(self.mem[o..o + 8].try_into().unwrap())
    }

    fn write_u32(&mut self, offset: u64, value: u32) {
        self.writes_u32.push((offset, value));
        self.set_bytes(offset, &value.to_le_bytes());
    }

    fn write_u64(&mut self, offset: u64, value: u64) {
        self.set_bytes(offset, &value.to_le_bytes());
    }
}

/// Typed access to the controller registers over an `Mmio`.
pub struct ControllerRegs<M: Mmio> {
    mmio: M,
}

impl<M: Mmio> ControllerRegs<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio }
    }

    pub fn mmio(&mut self) -> &mut M {
        &mut self.mmio
    }

    pub fn capabilities(&self) -> Capabilities {
        Capabilities::parse(self.mmio.read_u64(REG_CAP))
    }

    pub fn version(&self) -> u32 {
        self.mmio.read_u32(REG_VERSION)
    }

    pub fn controller_config(&self) -> u32 {
        self.mmio.read_u32(REG_CC)
    }

    pub fn set_controller_config(&mut self, value: u32) {
        self.mmio.write_u32(REG_CC, value);
    }

    pub fn status(&self) -> u32 {
        self.mmio.read_u32(REG_CSTS)
    }

    pub fn is_ready(&self) -> bool {
        self.status() & CSTS_RDY != 0
    }

    pub fn has_fatal_status(&self) -> bool {
        self.status() & CSTS_CFS != 0
    }

    /// AQA: bits 11:0 = admin CQ size - 1, bits 27:16 = admin SQ size - 1.
    pub fn set_admin_queue_attrs(&mut self, sq_size: u16, cq_size: u16) {
        let value = ((sq_size.saturating_sub(1) as u32) << 16)
            | (cq_size.saturating_sub(1) as u32);
        self.mmio.write_u32(REG_AQA, value);
    }

    pub fn set_admin_sq_addr(&mut self, addr: u64) {
        self.mmio.write_u64(REG_ASQ, addr);
    }

    pub fn set_admin_cq_addr(&mut self, addr: u64) {
        self.mmio.write_u64(REG_ACQ, addr);
    }

    /// Ring a submission-queue doorbell with the new tail pointer.
    pub fn ring_sq_doorbell(&mut self, queue_id: u16, tail: u16, stride: u8) {
        let offset = DOORBELL_BASE + (2 * queue_id as u64) * (4u64 << stride);
        self.mmio.write_u32(offset, tail as u32);
    }

    /// Ring a completion-queue doorbell with the new head pointer.
    pub fn ring_cq_doorbell(&mut self, queue_id: u16, head: u16, stride: u8) {
        let offset = DOORBELL_BASE + (2 * queue_id as u64 + 1) * (4u64 << stride);
        self.mmio.write_u32(offset, head as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_parsing() {
        // MQES = 0x3FF (1023 -> max 1024 entries), TO = 10 (5000 ms),
        // DSTRD = 0, MPSMIN = 0, MPSMAX = 0, CSS bit 0 set.
        let cap: u64 = 0x3FF | (10 << 24) | (1 << 37);
        let c = Capabilities::parse(cap);
        assert_eq!(c.max_queue_entries, 1024);
        assert_eq!(c.timeout_ms, 5000);
        assert_eq!(c.doorbell_stride, 0);
        assert!(c.css_nvm);
        assert!(!c.contiguous_queues_required);
        // Doorbell offsets with stride 0: SQ0 0x1000, CQ0 0x1004,
        // SQ1 0x1008, CQ1 0x100C.
        assert_eq!(c.doorbell_offset(0, false), 0x1000);
        assert_eq!(c.doorbell_offset(0, true), 0x1004);
        assert_eq!(c.doorbell_offset(1, false), 0x1008);
        assert_eq!(c.doorbell_offset(1, true), 0x100C);
        // Stride 1 doubles the spacing.
        let mut c2 = c;
        c2.doorbell_stride = 1;
        assert_eq!(c2.doorbell_offset(0, true), 0x1008);
        assert_eq!(c2.doorbell_offset(1, false), 0x1010);
    }

    #[test]
    fn cap_zero_means_one_entry() {
        let c = Capabilities::parse(0);
        assert_eq!(c.max_queue_entries, 1);
        assert_eq!(c.timeout_ms, 0);
    }

    #[test]
    fn build_cc_encodes_entry_sizes() {
        // Enabled, 64-byte SQ entries (6), 16-byte CQ entries (4).
        assert_eq!(build_cc(true, 6, 4), 1 | (6 << 16) | (4 << 20));
        assert_eq!(build_cc(false, 6, 4), (6 << 16) | (4 << 20));
    }

    #[test]
    fn regs_read_write_and_status_bits() {
        let mut regs = ControllerRegs::new(MockMmio::new(0x2000));
        regs.mmio().set_u64(REG_CAP, 0x3FF | (1 << 37));
        regs.mmio().set_u32(REG_VERSION, 0x0001_0400);
        assert_eq!(regs.version(), 0x0001_0400);
        assert_eq!(regs.capabilities().max_queue_entries, 1024);
        regs.set_controller_config(build_cc(true, 6, 4));
        assert_eq!(regs.controller_config(), build_cc(true, 6, 4));
        assert!(!regs.is_ready());
        regs.mmio().set_u32(REG_CSTS, CSTS_RDY);
        assert!(regs.is_ready());
        assert!(!regs.has_fatal_status());
        regs.mmio().set_u32(REG_CSTS, CSTS_CFS);
        assert!(regs.has_fatal_status());
    }

    #[test]
    fn admin_queue_attrs_and_addresses() {
        let mut regs = ControllerRegs::new(MockMmio::new(0x2000));
        regs.set_admin_queue_attrs(64, 64);
        // AQA = (63 << 16) | 63.
        assert_eq!(regs.mmio().read_u32(REG_AQA), (63 << 16) | 63);
        regs.set_admin_sq_addr(0x1000_0000);
        regs.set_admin_cq_addr(0x1000_1000);
        assert_eq!(regs.mmio().read_u64(REG_ASQ), 0x1000_0000);
        assert_eq!(regs.mmio().read_u64(REG_ACQ), 0x1000_1000);
    }

    #[test]
    fn doorbells_ring_the_right_offsets() {
        let mut regs = ControllerRegs::new(MockMmio::new(0x2000));
        regs.ring_sq_doorbell(1, 7, 0);
        regs.ring_cq_doorbell(1, 3, 0);
        assert_eq!(regs.mmio().last_write_u32(0x1008), Some(7));
        assert_eq!(regs.mmio().last_write_u32(0x100C), Some(3));
    }

    #[test]
    fn mock_mmio_out_of_range_reads_zero() {
        let mmio = MockMmio::new(0x100);
        assert_eq!(mmio.read_u32(0x1000), 0);
        assert_eq!(mmio.read_u64(0x1000), 0);
    }
}
