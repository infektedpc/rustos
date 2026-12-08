//! Intel e1000 (82540EM / 82545EM / 82574L) gigabit Ethernet driver.
//!
//! Register map and descriptor-ring model follow the Intel 8254x
//! datasheet / OSDev "Intel 8254x" page. The driver is generic over
//! `Mmio` so host tests can use `MockMmio`; a kernel maps the NIC's
//! memory BAR (from `pci::Bar`) and implements `Mmio` with volatile
//! reads/writes.
//!
//! ```text
//! TX ring (driver -> NIC)              RX ring (NIC -> driver)
//!   TDH = next descriptor to clean       RDH = next descriptor to check
//!   TDT = next descriptor to fill        RDT = last descriptor freed
//!   TxDesc.cmd: EOP | IFCS | RS          RxDesc.status: DD | EOP
//! ```
//!
//! Frame data itself is never copied by this driver: the caller owns
//! the DMA buffers and hands the driver their (physical) addresses.
//! On the host, tests use fake addresses and check the descriptor
//! fields the driver wrote — real DMA only happens on hardware.

use crate::device::MacAddress;

/// e1000 register offsets (byte offsets into the MMIO BAR).
pub mod reg {
    pub const CTRL: u32 = 0x0000;
    pub const STATUS: u32 = 0x0008;
    pub const CTRL_EXT: u32 = 0x0018;
    pub const ICR: u32 = 0x00C0;
    pub const IMS: u32 = 0x00D0;
    pub const RCTL: u32 = 0x0100;
    pub const TCTL: u32 = 0x0400;
    pub const TIPG: u32 = 0x0410;
    pub const RDBAL: u32 = 0x2800;
    pub const RDBAH: u32 = 0x2804;
    pub const RDLEN: u32 = 0x2808;
    pub const RDH: u32 = 0x2810;
    pub const RDT: u32 = 0x2818;
    pub const TDBAL: u32 = 0x3800;
    pub const TDBAH: u32 = 0x3804;
    pub const TDLEN: u32 = 0x3808;
    pub const TDH: u32 = 0x3810;
    pub const TDT: u32 = 0x3818;
    pub const MTA: u32 = 0x5200;
    pub const RAL0: u32 = 0x5400;
    pub const RAH0: u32 = 0x5404;
}

/// CTRL bits.
pub const CTRL_RST: u32 = 0x0400_0000;
/// STATUS bits.
pub const STATUS_LINK_UP: u32 = 0x0000_0002;
/// RCTL bits.
pub const RCTL_EN: u32 = 0x0000_0002;
pub const RCTL_BAM: u32 = 0x0000_8000;
/// TCTL bits.
pub const TCTL_EN: u32 = 0x0000_0002;
pub const TCTL_PSP: u32 = 0x0000_0008;
/// TIPG value used by the OSDev tutorial driver (IPGT 10, IPGR1 8, IPGR2 6).
pub const TIPG_DEFAULT: u32 = 0x0060_200A;
/// Interrupt bits (ICR/IMS).
pub const INT_TXDW: u32 = 0x0000_0001;
pub const INT_LSC: u32 = 0x0000_0004;
pub const INT_RXDMT0: u32 = 0x0000_0010;
pub const INT_RXT0: u32 = 0x0000_0080;

/// RX descriptor status bits.
pub const RXD_STAT_DD: u8 = 0x01;
pub const RXD_STAT_EOP: u8 = 0x02;
/// TX descriptor command bits.
pub const TXD_CMD_EOP: u8 = 0x01;
pub const TXD_CMD_IFCS: u8 = 0x02;
pub const TXD_CMD_RS: u8 = 0x08;
/// TX descriptor status bits.
pub const TXD_STAT_DD: u8 = 0x01;

/// Maximum Ethernet frame the driver will transmit (1518 incl. CRC
/// handling by the NIC when IFCS is set).
pub const MAX_FRAME_LEN: usize = 1518;

/// Memory-mapped register access.
pub trait Mmio {
    fn read_u32(&mut self, offset: u32) -> u32;
    fn write_u32(&mut self, offset: u32, value: u32);
}

/// In-memory fake MMIO window for host tests. Covers offsets
/// 0x0000..0x7FFF (the e1000 registers live below 0x5408).
pub struct MockMmio {
    regs: [u32; 8192],
    write_log: [(u32, u32); 512],
    write_log_len: usize,
}

impl MockMmio {
    pub fn new() -> Self {
        Self { regs: [0; 8192], write_log: [(0, 0); 512], write_log_len: 0 }
    }
    pub fn set(&mut self, offset: u32, value: u32) {
        let idx = (offset / 4) as usize;
        if idx < self.regs.len() {
            self.regs[idx] = value;
        }
    }
    pub fn get(&self, offset: u32) -> u32 {
        let idx = (offset / 4) as usize;
        if idx < self.regs.len() {
            self.regs[idx]
        } else {
            0
        }
    }
    pub fn write_log_len(&self) -> usize {
        self.write_log_len
    }
    /// Did the driver write `value` to `offset` at any point?
    pub fn wrote(&self, offset: u32, value: u32) -> bool {
        (0..self.write_log_len).any(|i| self.write_log[i] == (offset, value))
    }
    /// Last value written to `offset`, if any.
    pub fn last_written(&self, offset: u32) -> Option<u32> {
        (0..self.write_log_len)
            .rev()
            .find(|&i| self.write_log[i].0 == offset)
            .map(|i| self.write_log[i].1)
    }
}

impl Default for MockMmio {
    fn default() -> Self {
        Self::new()
    }
}

impl Mmio for MockMmio {
    fn read_u32(&mut self, offset: u32) -> u32 {
        self.get(offset)
    }
    fn write_u32(&mut self, offset: u32, value: u32) {
        self.set(offset, value);
        if self.write_log_len < self.write_log.len() {
            self.write_log[self.write_log_len] = (offset, value);
            self.write_log_len += 1;
        }
    }
}

/// A 16-byte receive descriptor (legacy format).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct RxDesc {
    pub buffer_addr: u64,
    pub length: u16,
    pub checksum: u16,
    pub status: u8,
    pub errors: u8,
    pub special: u16,
}

impl RxDesc {
    pub fn is_done(&self) -> bool {
        self.status & RXD_STAT_DD != 0
    }
    pub fn is_end_of_packet(&self) -> bool {
        self.status & RXD_STAT_EOP != 0
    }
}

/// A 16-byte transmit descriptor (legacy format).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct TxDesc {
    pub buffer_addr: u64,
    pub length: u16,
    pub cso: u8,
    pub cmd: u8,
    pub status: u8,
    pub css: u8,
    pub special: u16,
}

impl TxDesc {
    pub fn is_done(&self) -> bool {
        self.status & TXD_STAT_DD != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum E1000Error {
    FrameEmpty,
    FrameTooLarge(usize),
    RingEmpty,
}

/// The e1000 driver, generic over the MMIO window.
pub struct E1000<M: Mmio> {
    mmio: M,
    rx_len: usize,
    tx_len: usize,
    rx_head: usize,
    tx_tail: usize,
}

impl<M: Mmio> E1000<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio, rx_len: 0, tx_len: 0, rx_head: 0, tx_tail: 0 }
    }

    pub fn mmio(&mut self) -> &mut M {
        &mut self.mmio
    }

    fn read(&mut self, offset: u32) -> u32 {
        self.mmio.read_u32(offset)
    }
    fn write(&mut self, offset: u32, value: u32) {
        self.mmio.write_u32(offset, value);
    }

    /// Reset the device: assert CTRL.RST, then clear it. The caller
    /// should re-run `init_rx`/`init_tx` afterwards.
    pub fn reset(&mut self) {
        self.write(reg::CTRL, CTRL_RST);
        self.write(reg::CTRL, 0);
        self.rx_head = 0;
        self.tx_tail = 0;
    }

    /// MAC address from the receive-address registers RAL0/RAH0.
    pub fn mac_address(&mut self) -> MacAddress {
        let low = self.read(reg::RAL0);
        let high = self.read(reg::RAH0);
        MacAddress([
            low as u8,
            (low >> 8) as u8,
            (low >> 16) as u8,
            (low >> 24) as u8,
            high as u8,
            (high >> 8) as u8,
        ])
    }

    /// True when STATUS.LU (link up) is set.
    pub fn link_up(&mut self) -> bool {
        self.read(reg::STATUS) & STATUS_LINK_UP != 0
    }

    /// Enable the given interrupt sources in IMS.
    pub fn enable_interrupts(&mut self, mask: u32) {
        self.write(reg::IMS, mask);
    }

    /// Set up the RX descriptor ring. `ring` is the caller-owned
    /// descriptor array; `ring_phys` is its physical address, and
    /// each descriptor's `buffer_addr` must already point at a
    /// caller-owned DMA buffer. RDT is set to len-1 so the NIC owns
    /// every descriptor.
    pub fn init_rx(&mut self, ring: &mut [RxDesc], ring_phys: u64) {
        let len = ring.len();
        self.rx_len = len;
        self.rx_head = 0;
        for desc in ring.iter_mut() {
            desc.status = 0;
        }
        self.write(reg::RDBAL, ring_phys as u32);
        self.write(reg::RDBAH, (ring_phys >> 32) as u32);
        self.write(reg::RDLEN, (len * core::mem::size_of::<RxDesc>()) as u32);
        self.write(reg::RDH, 0);
        self.write(reg::RDT, (len - 1) as u32);
        self.write(reg::RCTL, RCTL_EN | RCTL_BAM);
    }

    /// Set up the TX descriptor ring.
    pub fn init_tx(&mut self, ring: &mut [TxDesc], ring_phys: u64) {
        let len = ring.len();
        self.tx_len = len;
        self.tx_tail = 0;
        for desc in ring.iter_mut() {
            desc.status = 0;
        }
        self.write(reg::TDBAL, ring_phys as u32);
        self.write(reg::TDBAH, (ring_phys >> 32) as u32);
        self.write(reg::TDLEN, (len * core::mem::size_of::<TxDesc>()) as u32);
        self.write(reg::TDH, 0);
        self.write(reg::TDT, 0);
        self.write(reg::TCTL, TCTL_EN | TCTL_PSP);
        self.write(reg::TIPG, TIPG_DEFAULT);
    }

    /// Queue one frame for transmission. `frame_phys` is the physical
    /// address of the caller's buffer holding `len` bytes. Returns the
    /// descriptor index used. The NIC sets DD on the descriptor when
    /// the frame has gone out; the caller reclaims it by checking
    /// `TxDesc::is_done`.
    pub fn transmit(
        &mut self,
        ring: &mut [TxDesc],
        frame_phys: u64,
        len: usize,
    ) -> Result<usize, E1000Error> {
        if len == 0 {
            return Err(E1000Error::FrameEmpty);
        }
        if len > MAX_FRAME_LEN {
            return Err(E1000Error::FrameTooLarge(len));
        }
        if self.tx_len == 0 || ring.is_empty() {
            return Err(E1000Error::RingEmpty);
        }
        let idx = self.tx_tail;
        let desc = &mut ring[idx];
        desc.buffer_addr = frame_phys;
        desc.length = len as u16;
        desc.cso = 0;
        desc.cmd = TXD_CMD_EOP | TXD_CMD_IFCS | TXD_CMD_RS;
        desc.status = 0;
        desc.css = 0;
        desc.special = 0;
        self.tx_tail = (idx + 1) % self.tx_len;
        self.write(reg::TDT, self.tx_tail as u32);
        Ok(idx)
    }

    /// Poll the RX ring. Returns `(frame_len, buffer_phys)` for the
    /// next completed descriptor, or `None` when the NIC has not
    /// delivered a frame yet. The descriptor is freed back to the NIC
    /// (RDT advanced) and its status cleared, so the caller must copy
    /// the frame out of the buffer first.
    pub fn receive(&mut self, ring: &mut [RxDesc]) -> Option<(usize, u64)> {
        if self.rx_len == 0 || ring.is_empty() {
            return None;
        }
        let idx = self.rx_head;
        let desc = &mut ring[idx];
        if !desc.is_done() {
            return None;
        }
        let len = desc.length as usize;
        let buf = desc.buffer_addr;
        desc.status = 0;
        desc.length = 0;
        self.rx_head = (idx + 1) % self.rx_len;
        // Free the descriptor back to the NIC.
        self.write(reg::RDT, idx as u32);
        Some((len, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac_regs() -> MockMmio {
        let mut mmio = MockMmio::new();
        // MAC 52:54:00:12:34:56 (QEMU's default).
        // RAL0 low dword: bytes 52 54 00 12 -> 0x12005452.
        mmio.set(reg::RAL0, 0x1200_5452);
        mmio.set(reg::RAH0, 0x0000_5634);
        mmio
    }

    #[test]
    fn mac_address_from_ral_rah() {
        let mut nic = E1000::new(mac_regs());
        assert_eq!(nic.mac_address(), MacAddress([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]));
    }

    #[test]
    fn link_up_reads_status_bit() {
        let mut mmio = MockMmio::new();
        mmio.set(reg::STATUS, STATUS_LINK_UP);
        let mut nic = E1000::new(mmio);
        assert!(nic.link_up());
        nic.mmio().set(reg::STATUS, 0);
        assert!(!nic.link_up());
    }

    #[test]
    fn reset_asserts_ctrl_rst() {
        let mut nic = E1000::new(MockMmio::new());
        nic.reset();
        assert!(nic.mmio().wrote(reg::CTRL, CTRL_RST));
        assert_eq!(nic.mmio().last_written(reg::CTRL), Some(0));
    }

    #[test]
    fn init_rx_programs_ring_registers() {
        let mut nic = E1000::new(MockMmio::new());
        let mut ring = [RxDesc::default(); 32];
        for (i, d) in ring.iter_mut().enumerate() {
            d.buffer_addr = 0x1000_0000 + (i as u64) * 2048;
        }
        nic.init_rx(&mut ring, 0x2000_0000);
        let m = nic.mmio();
        assert_eq!(m.get(reg::RDBAL), 0x2000_0000);
        assert_eq!(m.get(reg::RDLEN), 32 * 16);
        assert_eq!(m.get(reg::RDT), 31);
        assert_eq!(m.get(reg::RCTL), RCTL_EN | RCTL_BAM);
    }

    #[test]
    fn init_tx_programs_ring_registers() {
        let mut nic = E1000::new(MockMmio::new());
        let mut ring = [TxDesc::default(); 16];
        nic.init_tx(&mut ring, 0x3000_0000);
        let m = nic.mmio();
        assert_eq!(m.get(reg::TDBAL), 0x3000_0000);
        assert_eq!(m.get(reg::TDLEN), 16 * 16);
        assert_eq!(m.get(reg::TCTL), TCTL_EN | TCTL_PSP);
        assert_eq!(m.get(reg::TIPG), TIPG_DEFAULT);
    }

    #[test]
    fn transmit_fills_descriptor_and_advances_tdt() {
        let mut nic = E1000::new(MockMmio::new());
        let mut ring = [TxDesc::default(); 8];
        nic.init_tx(&mut ring, 0x3000_0000);
        let idx = nic.transmit(&mut ring, 0x4000_1000, 64).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(ring[0].buffer_addr, 0x4000_1000);
        assert_eq!(ring[0].length, 64);
        assert_eq!(ring[0].cmd, TXD_CMD_EOP | TXD_CMD_IFCS | TXD_CMD_RS);
        assert_eq!(nic.mmio().get(reg::TDT), 1);
        // Second frame wraps through the ring.
        nic.transmit(&mut ring, 0x4000_2000, 100).unwrap();
        assert_eq!(nic.mmio().get(reg::TDT), 2);
        // Completion is signalled by DD.
        ring[0].status = TXD_STAT_DD;
        assert!(ring[0].is_done());
    }

    #[test]
    fn transmit_rejects_empty_and_oversize_frames() {
        let mut nic = E1000::new(MockMmio::new());
        let mut ring = [TxDesc::default(); 8];
        nic.init_tx(&mut ring, 0x3000_0000);
        assert_eq!(nic.transmit(&mut ring, 0x4000_1000, 0), Err(E1000Error::FrameEmpty));
        assert_eq!(
            nic.transmit(&mut ring, 0x4000_1000, MAX_FRAME_LEN + 1),
            Err(E1000Error::FrameTooLarge(MAX_FRAME_LEN + 1))
        );
    }

    #[test]
    fn receive_returns_completed_frame_and_frees_descriptor() {
        let mut nic = E1000::new(MockMmio::new());
        let mut ring = [RxDesc::default(); 4];
        for (i, d) in ring.iter_mut().enumerate() {
            d.buffer_addr = 0x5000_0000 + (i as u64) * 2048;
        }
        nic.init_rx(&mut ring, 0x2000_0000);
        // Nothing delivered yet.
        assert_eq!(nic.receive(&mut ring), None);
        // NIC delivers a 60-byte frame into descriptor 0.
        ring[0].status = RXD_STAT_DD | RXD_STAT_EOP;
        ring[0].length = 60;
        assert_eq!(nic.receive(&mut ring), Some((60, 0x5000_0000)));
        assert_eq!(ring[0].status, 0);
        assert_eq!(nic.mmio().get(reg::RDT), 0);
        // Next descriptor is still empty.
        assert_eq!(nic.receive(&mut ring), None);
    }

    #[test]
    fn descriptor_layout_is_16_bytes() {
        assert_eq!(core::mem::size_of::<RxDesc>(), 16);
        assert_eq!(core::mem::size_of::<TxDesc>(), 16);
    }

    #[test]
    fn enable_interrupts_writes_ims() {
        let mut nic = E1000::new(MockMmio::new());
        nic.enable_interrupts(INT_RXT0 | INT_LSC);
        assert_eq!(nic.mmio().get(reg::IMS), INT_RXT0 | INT_LSC);
    }
}
