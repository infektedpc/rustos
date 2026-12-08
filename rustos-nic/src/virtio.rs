//! virtio-net: feature negotiation and virtqueue layout.

//! Two transports exist for the same device:
//!
//! * **Legacy** (PCI device 0x1000): features/status in I/O ports
//!   (BAR0), queue selection via `VIRTIO_PCI_QUEUE_SEL` etc.
//! * **Modern** (PCI device 0x1041): the same registers reached
//!   through PCI capabilities — common config, notify config, ISR
//!   config, device config — instead of I/O ports.
//!
//! The queue model is identical on both: a virtqueue is a descriptor
//! table + an available ring (driver -> device) + a used ring
//! (device -> driver). This module implements the queue math and
//! feature negotiation; the transport-specific register poking is a
//! thin layer over `PortIo` / `Mmio` that the kernel supplies.

use alloc::vec::Vec;

/// virtio-net PCI vendor/device IDs.
pub const VENDOR_VIRTIO: u16 = 0x1AF4;
pub const DEVICE_NET_LEGACY: u16 = 0x1000;
pub const DEVICE_NET_MODERN: u16 = 0x1041;

/// virtio-net feature bits.
pub mod feat {
    pub const CSUM: u64 = 1 << 0;
    pub const GUEST_CSUM: u64 = 1 << 1;
    pub const CTRL_GUEST_OFFLOADS: u64 = 1 << 2;
    pub const MTU: u64 = 1 << 3;
    pub const MAC: u64 = 1 << 5;
    pub const GUEST_TSO4: u64 = 1 << 7;
    pub const GUEST_TSO6: u64 = 1 << 8;
    pub const GUEST_ECN: u64 = 1 << 9;
    pub const GUEST_UFO: u64 = 1 << 10;
    pub const HOST_TSO4: u64 = 1 << 11;
    pub const HOST_TSO6: u64 = 1 << 12;
    pub const HOST_ECN: u64 = 1 << 13;
    pub const HOST_UFO: u64 = 1 << 14;
    pub const MRG_RXBUF: u64 = 1 << 15;
    pub const STATUS: u64 = 1 << 16;
    pub const CTRL_VQ: u64 = 1 << 17;
    pub const CTRL_RX: u64 = 1 << 18;
    pub const CTRL_VLAN: u64 = 1 << 19;
    pub const GUEST_ANNOUNCE: u64 = 1 << 21;
    pub const MQ: u64 = 1 << 22;
    pub const CTRL_MAC_ADDR: u64 = 1 << 23;
    /// Features every virtio device offers (bits 24..31 are transport).
    pub const VERSION_1: u64 = 1 << 32;
    pub const ACCESS_PLATFORM: u64 = 1 << 33;
    pub const RING_PACKED: u64 = 1 << 34;
    pub const IN_ORDER: u64 = 1 << 35;
    pub const ORDER_PLATFORM: u64 = 1 << 36;
    pub const SR_IOV: u64 = 1 << 37;
    pub const NOTIFICATION_DATA: u64 = 1 << 38;
}

/// Device status bits (written to the status register in order).
pub mod status {
    pub const ACKNOWLEDGE: u8 = 1;
    pub const DRIVER: u8 = 2;
    pub const DRIVER_OK: u8 = 4;
    pub const FEATURES_OK: u8 = 8;
    pub const DEVICE_NEEDS_RESET: u8 = 64;
    pub const FAILED: u8 = 128;
}

/// Legacy transport I/O-port offsets (from the I/O BAR base).
pub mod legacy {
    pub const HOST_FEATURES: u16 = 0;
    pub const GUEST_FEATURES: u16 = 4;
    pub const QUEUE_PFN: u16 = 8;
    pub const QUEUE_NUM: u16 = 12;
    pub const QUEUE_SEL: u16 = 14;
    pub const QUEUE_NOTIFY: u16 = 16;
    pub const DEVICE_STATUS: u16 = 18;
    pub const ISR_STATUS: u16 = 19;
    pub const DEVICE_CONFIG: u16 = 20;
}

/// Modern transport PCI capability types.
pub mod cap {
    pub const COMMON_CFG: u8 = 1;
    pub const NOTIFY_CFG: u8 = 2;
    pub const ISR_CFG: u8 = 3;
    pub const DEVICE_CFG: u8 = 4;
    pub const PCI_CFG: u8 = 5;
}

/// Descriptor flags.
pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;
pub const DESC_F_INDIRECT: u16 = 4;

/// Maximum virtqueue size the driver will request.
pub const MAX_QUEUE_SIZE: u16 = 256;

/// Negotiate features: accept every wanted feature the device offers,
/// and report which wanted features the device lacks.
/// Returns `(accepted, missing)`.
pub fn negotiate(device_features: u64, wanted: u64) -> (u64, u64) {
    let accepted = device_features & wanted;
    (accepted, wanted & !device_features)
}

/// One 16-byte virtqueue descriptor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtqDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl VirtqDesc {
    pub fn is_writable(&self) -> bool {
        self.flags & DESC_F_WRITE != 0
    }
    pub fn has_next(&self) -> bool {
        self.flags & DESC_F_NEXT != 0
    }
}

/// A used-ring entry: which descriptor chain completed, and how many
/// bytes the device wrote into it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct UsedElem {
    pub id: u32,
    pub len: u32,
}

/// A virtqueue: descriptor table + available ring + used ring.
/// The rings are caller-owned slices (backed by DMA memory on real
/// hardware); this struct only tracks the indices and builds chains.
pub struct Virtqueue<'a> {
    pub descs: &'a mut [VirtqDesc],
    /// Available-ring flags + index + ring entries.
    pub avail_idx: u16,
    pub avail_ring: &'a mut [u16],
    /// Used-ring index last seen by the driver.
    pub used_idx: u16,
    pub used_ring: &'a mut [UsedElem],
    /// Next free descriptor index.
    free_head: u16,
}

impl<'a> Virtqueue<'a> {
    pub fn new(
        descs: &'a mut [VirtqDesc],
        avail_ring: &'a mut [u16],
        used_ring: &'a mut [UsedElem],
    ) -> Self {
        Self { descs, avail_idx: 0, avail_ring, used_idx: 0, used_ring, free_head: 0 }
    }

    pub fn size(&self) -> u16 {
        self.descs.len() as u16
    }

    /// Build a descriptor chain for a buffer: one descriptor per
    /// segment in `segments` (each `(addr, len, writable)`), linked
    /// with NEXT. Returns the head descriptor index, or `None` when
    /// the table is full. Descriptors are allocated from the free
    /// head in order (a real driver would keep a free list; the
    /// chain is reclaimed in `reclaim_used`).
    pub fn add_chain(&mut self, segments: &[(u64, u32, bool)]) -> Option<u16> {
        if segments.is_empty() || self.free_head as usize + segments.len() > self.descs.len() {
            return None;
        }
        let head = self.free_head;
        for (i, (addr, len, writable)) in segments.iter().enumerate() {
            let idx = head as usize + i;
            let mut flags = 0u16;
            if *writable {
                flags |= DESC_F_WRITE;
            }
            if i + 1 < segments.len() {
                flags |= DESC_F_NEXT;
            }
            self.descs[idx] = VirtqDesc {
                addr: *addr,
                len: *len,
                flags,
                next: if i + 1 < segments.len() { head + i as u16 + 1 } else { 0 },
            };
        }
        self.free_head += segments.len() as u16;
        Some(head)
    }

    /// Publish a chain head on the available ring so the device
    /// picks it up. Returns the avail index used.
    pub fn publish(&mut self, head: u16) -> u16 {
        let slot = (self.avail_idx as usize) % self.avail_ring.len();
        self.avail_ring[slot] = head;
        let idx = self.avail_idx;
        self.avail_idx = self.avail_idx.wrapping_add(1);
        idx
    }

    /// Has the device completed any chain since the last call?
    /// `used_idx_hw` is the used ring's idx field as read from the
    /// device. Returns the completed entries (id, len) since then.
    pub fn completed_since(&self, used_idx_hw: u16) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let mut i = self.used_idx;
        while i != used_idx_hw {
            let slot = (i as usize) % self.used_ring.len();
            let elem = self.used_ring[slot];
            out.push((elem.id, elem.len));
            i = i.wrapping_add(1);
        }
        out
    }

    /// Mark used entries up to `used_idx_hw` as consumed and reclaim
    /// their descriptors (reset the free head when everything has
    /// been reclaimed — a simplification a real driver replaces with
    /// a free list).
    pub fn reclaim_used(&mut self, used_idx_hw: u16) {
        self.used_idx = used_idx_hw;
        if used_idx_hw == self.avail_idx {
            self.free_head = 0;
        }
    }
}

/// The virtio-net device: negotiated features + its queues.
/// Queue 0 = receive, queue 1 = transmit, queue 2 = control (optional).
pub struct VirtioNet {
    pub features: u64,
    pub mac: Option<crate::device::MacAddress>,
    pub mtu: Option<u16>,
    pub num_queues: u16,
}

impl VirtioNet {
    pub fn new() -> Self {
        Self { features: 0, mac: None, mtu: None, num_queues: 2 }
    }

    /// Run feature negotiation against what the device offers.
    /// Requires VERSION_1; returns the missing wanted features.
    pub fn negotiate(&mut self, device_features: u64, wanted: u64) -> Result<u64, u64> {
        if device_features & feat::VERSION_1 == 0 {
            return Err(wanted);
        }
        let (accepted, missing) = negotiate(device_features, wanted);
        self.features = accepted;
        if self.features & feat::MQ != 0 {
            self.num_queues = 4;
        }
        Ok(missing)
    }

    pub fn has_feature(&self, feature: u64) -> bool {
        self.features & feature != 0
    }

    /// Parse the device config area (legacy offset 20): MAC at 0..6
    /// when the MAC feature was negotiated, MTU at 6..8 when MTU was.
    pub fn parse_config(&mut self, config: &[u8]) {
        if self.has_feature(feat::MAC) && config.len() >= 6 {
            self.mac = Some(crate::device::MacAddress([
                config[0], config[1], config[2], config[3], config[4], config[5],
            ]));
        }
        if self.has_feature(feat::MTU) && config.len() >= 8 {
            self.mtu = Some(u16::from_le_bytes([config[6], config[7]]));
        }
    }
}

impl Default for VirtioNet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn feature_negotiation_accepts_only_offered() {
        let device = feat::VERSION_1 | feat::MAC | feat::MTU | feat::CSUM;
        let wanted = feat::VERSION_1 | feat::MAC | feat::MQ;
        let (accepted, missing) = negotiate(device, wanted);
        assert_eq!(accepted, feat::VERSION_1 | feat::MAC);
        assert_eq!(missing, feat::MQ);
    }

    #[test]
    fn negotiate_requires_version_1() {
        let mut dev = VirtioNet::new();
        assert!(dev.negotiate(feat::MAC, feat::MAC).is_err());
        let missing = dev
            .negotiate(feat::VERSION_1 | feat::MAC | feat::MTU, feat::VERSION_1 | feat::MAC)
            .unwrap();
        assert_eq!(missing, 0);
        assert!(dev.has_feature(feat::MAC));
        assert!(!dev.has_feature(feat::MTU));
    }

    #[test]
    fn mq_feature_adds_queues() {
        let mut dev = VirtioNet::new();
        dev.negotiate(feat::VERSION_1 | feat::MQ, feat::VERSION_1 | feat::MQ).unwrap();
        assert_eq!(dev.num_queues, 4);
    }

    #[test]
    fn parse_config_reads_mac_and_mtu() {
        let mut dev = VirtioNet::new();
        dev.negotiate(feat::VERSION_1 | feat::MAC | feat::MTU, feat::VERSION_1 | feat::MAC | feat::MTU)
            .unwrap();
        let config = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0xDC, 0x05, 0, 0];
        dev.parse_config(&config);
        assert_eq!(dev.mac, Some(crate::device::MacAddress([0x52, 0x54, 0x00, 0x12, 0x34, 0x56])));
        assert_eq!(dev.mtu, Some(1500));
    }

    #[test]
    fn virtqueue_chain_and_publish() {
        let mut descs = vec![VirtqDesc::default(); 8];
        let mut avail = vec![0u16; 8];
        let mut used = vec![UsedElem::default(); 8];
        let mut q = Virtqueue::new(&mut descs, &mut avail, &mut used);
        // TX chain: one readable descriptor (the frame header + body
        // would be two segments; here one segment is enough).
        let head = q.add_chain(&[(0x4000_0000, 64, false)]).unwrap();
        assert_eq!(head, 0);
        assert!(!q.descs[0].is_writable());
        assert!(!q.descs[0].has_next());
        let idx = q.publish(head);
        assert_eq!(idx, 0);
        assert_eq!(q.avail_ring[0], 0);
        assert_eq!(q.avail_idx, 1);
    }

    #[test]
    fn virtqueue_multi_segment_chain_links_next() {
        let mut descs = vec![VirtqDesc::default(); 8];
        let mut avail = vec![0u16; 8];
        let mut used = vec![UsedElem::default(); 8];
        let mut q = Virtqueue::new(&mut descs, &mut avail, &mut used);
        // RX chain: header (writable) + body (writable), linked.
        let head = q
            .add_chain(&[(0x5000_0000, 12, true), (0x5000_1000, 2048, true)])
            .unwrap();
        assert_eq!(head, 0);
        assert!(q.descs[0].has_next());
        assert_eq!(q.descs[0].next, 1);
        assert!(q.descs[0].is_writable());
        assert!(!q.descs[1].has_next());
        assert_eq!(q.descs[1].addr, 0x5000_1000);
    }

    #[test]
    fn virtqueue_rejects_chain_when_full() {
        let mut descs = vec![VirtqDesc::default(); 2];
        let mut avail = vec![0u16; 2];
        let mut used = vec![UsedElem::default(); 2];
        let mut q = Virtqueue::new(&mut descs, &mut avail, &mut used);
        assert!(q.add_chain(&[(0x1000, 10, false), (0x2000, 10, false)]).is_some());
        assert!(q.add_chain(&[(0x3000, 10, false)]).is_none());
        assert!(q.add_chain(&[]).is_none());
    }

    #[test]
    fn used_ring_completion_tracking() {
        let mut descs = vec![VirtqDesc::default(); 8];
        let mut avail = vec![0u16; 8];
        let mut used = vec![UsedElem::default(); 8];
        let mut q = Virtqueue::new(&mut descs, &mut avail, &mut used);
        let head = q.add_chain(&[(0x4000_0000, 64, false)]).unwrap();
        q.publish(head);
        // Device completes it: writes used[0] and bumps its used idx.
        q.used_ring[0] = UsedElem { id: head as u32, len: 64 };
        let done = q.completed_since(1);
        assert_eq!(done, vec![(0, 64)]);
        q.reclaim_used(1);
        assert_eq!(q.used_idx, 1);
        // Everything reclaimed -> descriptors reusable.
        assert!(q.add_chain(&[(0x4000_0000, 64, false)]).is_some());
    }

    #[test]
    fn descriptor_layout_is_16_bytes() {
        assert_eq!(core::mem::size_of::<VirtqDesc>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
    }
}
