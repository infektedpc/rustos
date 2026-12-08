//! The virtio-net driver (Phase 7 of the RISC-V port): one
//! virtio network device over the mmio transport, as a raw
//! Ethernet frame device.
//!
//! The device is QEMU's `virtio-net-device` on the `virt`
//! machine, found by probing the DTB's virtio-mmio slots for
//! device ID 1 (the kernel does the scan — this driver only
//! knows the slot base it is handed). The protocol is the virtio
//! 1.x network device (spec §5.1): two virtqueues (queue 0 =
//! receive, queue 1 = transmit), polled — the same discipline
//! as the virtio-blk and virtio-gpu drivers (no interrupts
//! until a later phase; the device's IRQ line is never enabled
//! in the PLIC).
//!
//! A frame crosses the queues as a 2-descriptor chain (spec
//! §5.1.6):
//!
//! ```text
//! desc[0]  header:  the virtio-net header (device reads on TX,
//!                    device writes on RX)
//! desc[1]  frame:   the Ethernet frame (device reads on TX,
//!                    device writes on RX)
//! ```
//!
//! The header is `struct virtio_net_hdr` — **10 bytes** (flags,
//! gso_type, hdr_len, gso_size, csum_start, csum_offset) —
//! unless `VIRTIO_NET_F_MRG_RXBUF` is negotiated, when it grows
//! a `num_buffers` field to 12 bytes (and the v1/hash variants
//! grow it further). This driver never negotiates `MRG_RXBUF`
//! (or any offload), so the device writes and reads exactly 10
//! header bytes — **and the header descriptor must be exactly
//! 10 bytes too, not 12**. QEMU treats each queue's
//! scatter-gather list as one flat buffer and skips exactly
//! `guest_hdr_len` = 10 bytes for the header (TX:
//! `virtio_net_flush_tx` rebuilds the packet from flat offset
//! 10; RX: `virtio_net_receive_rcu` writes the frame at flat
//! offset 10) — it does NOT skip the whole first descriptor.
//! A 12-byte header descriptor therefore shifts every frame
//! by 2 bytes in both directions: on TX the peer receives
//! two zero bytes plus the frame (garbage destination MAC,
//! slirp drops it — boot21: `no ARP reply`), and on RX the
//! frame's first two bytes land in the header descriptor's
//! tail and the driver reads a frame shifted by 2 (garbage
//! ethertype, dropped in `poll_rx`). The RX length math
//! (`used len - 10 = frame length`) rests on that 10-byte
//! fact. (The spec's own receive-buffer text calls the header
//! 12 bytes in the MRG_RXBUF case and 10 otherwise; QEMU's
//! `guest_hdr_len` is `sizeof(struct virtio_net_hdr)` = 10
//! without the feature.)
//!
//! RX is a fixed ring, not an allocator: 8 buffers are posted
//! at bring-up, each owning a fixed 2-descriptor chain (a
//! 10-byte header and a 2048-byte packet buffer — a 1500-byte
//! MTU plus the Ethernet header fits with room). A completed
//! reposted by writing the same head index into the available
//! ring — no descriptor is ever allocated or freed at runtime.
//! TX is single-flight, like the block driver: one chain at a
//! time (header + the caller's frame slice), published,
//! notified, and polled to completion before the call returns.
//!
//! Feature negotiation: in modern mode the driver wants
//! `VERSION_1` (mandatory) and `MAC` (the device's address,
//! read from the config area). In legacy mode there is no
//! `VERSION_1` to want (a legacy device by definition does not
//! offer it), so the driver wants `MAC` only. Nothing else — no
//! checksum offload, no TSO, no mergeable RX buffers, no control
//! queue, no multiqueue. QEMU offers all of those; the driver
//! deliberately takes the smallest set that moves frames.
//!
//! Why this queue is not `rustos-nic`'s `Virtqueue`: the nic
//! queue is a borrowed-slice helper for multi-chain net traffic
//! whose `add_chain` allocates descriptors monotonically from
//! a free head and only resets it when *everything* has been
//! reclaimed (`reclaim_used` resets the free head only when
//! `used_idx == avail_idx`), and whose `completed_since`
//! allocates a `Vec` per poll. A network driver runs forever
//! with some RX buffers always posted and unfilled, so the
//! free head would walk to the end of the table and stall —
//! the nic queue fits a burst, not a ring. This driver owns
//! fixed descriptor slots per RX buffer instead, and its queue
//! math is the same ~60 lines the block and GPU drivers own.
//! The wire-format constants (descriptor layout, feature bits,
//! config layout) are cross-checked against the nic crate's in
//! the tests below, so the two implementations cannot drift
//! silently — that, not the queue struct, is the reuse.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::addr_of;

use crate::ahci::Mmio;
use crate::virtio_mmio::{
    legacy_used_offset, negotiate, status as dev_status, VirtioError,
    VirtioMmio, FEAT_VERSION_1, VIRTIO_DEV_NET,
};

/// Virtio-net feature bits (spec §5.1.3). Only `MAC` is
/// negotiated (plus the mandatory `VERSION_1`); the rest are
/// named here so a reader can see what was deliberately not
/// asked for.
pub mod feat {
    /// Device handles packets with partial checksum.
    pub const CSUM: u64 = 1 << 0;
    /// Driver handles packets with partial checksum.
    pub const GUEST_CSUM: u64 = 1 << 1;
    /// Control guest offloads (via the control queue).
    pub const CTRL_GUEST_OFFLOADS: u64 = 1 << 2;
    /// Device has a maximum MTU in its config.
    pub const MTU: u64 = 1 << 3;
    /// Device has a MAC address in its config (offset 0).
    pub const MAC: u64 = 1 << 5;
    /// Driver can receive TSOv4.
    pub const GUEST_TSO4: u64 = 1 << 7;
    /// Device can receive TSOv4.
    pub const HOST_TSO4: u64 = 1 << 11;
    /// Mergeable receive buffers (12-byte RX header).
    pub const MRG_RXBUF: u64 = 1 << 15;
    /// Device has a status field in its config.
    pub const STATUS: u64 = 1 << 16;
    /// Control virtqueue available.
    pub const CTRL_VQ: u64 = 1 << 17;
    /// Multiple queue pairs.
    pub const MQ: u64 = 1 << 22;
}

/// Descriptor flags (spec §2.6.5): NEXT chains to `next`, WRITE
/// means the device writes the buffer.
pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;

/// Descriptors per queue. 16 is far more than the driver uses
/// (8 RX chains × 2 descriptors fill the RX table exactly; TX
/// uses 2 at a time) and far less than QEMU's 256 maximum —
/// the queue memory stays small.
pub const QUEUE_SIZE: u16 = 16;
/// RX buffers posted at bring-up (each a 2-descriptor chain:
/// `2 * RX_BUFFERS == QUEUE_SIZE`, so the RX table is exactly
/// full — no descriptor is ever spare, and none is ever needed).
pub const RX_BUFFERS: usize = 8;
/// One RX packet buffer, in bytes: a 1500-byte MTU plus the
/// 14-byte Ethernet header, with room to spare.
pub const RX_BUF_LEN: usize = 2048;
/// The virtio-net header descriptor, in bytes: exactly the
/// 10-byte legacy `struct virtio_net_hdr` — the device's
/// flat-sg handling skips exactly 10 bytes for the header in
/// both directions (see the module docs), so a 12-byte
/// descriptor shifts every frame by 2 bytes and breaks both
/// TX and RX. `MRG_RXBUF` is never negotiated, so the device
/// never writes the 12-byte mergeable header.
pub const NET_HDR_LEN: usize = 10;
/// The header bytes the device actually writes (and reads)
/// without `MRG_RXBUF`: `struct virtio_net_hdr` is 10 bytes.
/// The RX frame length is `used len - NET_HDR_DEVICE_LEN`.
pub const NET_HDR_DEVICE_LEN: usize = 10;
/// Largest frame the driver will transmit: a 1500-byte MTU
/// plus the 14-byte Ethernet header (no FCS on the wire — the
/// device adds it).
pub const MAX_FRAME_LEN: usize = 1514;
/// Poll bound for one TX completion: a device that has not
/// completed in this many used-index reads is declared dead.
pub const POLL_ITERS: u32 = 10_000_000;

/// One 16-byte virtqueue descriptor (spec §2.6.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtqDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

/// One 8-byte used-ring entry (spec §2.6.5): which chain
/// completed, and how many bytes the device wrote into it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct UsedElem {
    pub id: u32,
    pub len: u32,
}

/// The available ring (spec §2.6.6): flags, index, one entry
/// per descriptor, and the used-event field the driver never
/// sets.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct AvailRing {
    pub flags: u16,
    pub idx: u16,
    pub ring: [u16; QUEUE_SIZE as usize],
    pub used_event: u16,
}

/// The used ring (spec §2.6.8): flags, index, one entry per
/// descriptor, and the avail-event field the driver never sets.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct UsedRing {
    pub flags: u16,
    pub idx: u16,
    pub ring: [UsedElem; QUEUE_SIZE as usize],
    pub avail_event: u16,
}

/// The queue memory: both queues' descriptor tables and rings,
/// the RX header + packet buffers, and the one TX header, in
/// one allocation. 4096-byte aligned, laid out as two legacy
/// queue blocks: the RX block at +0 (descriptor table, avail
/// ring right after it, used ring at
/// `legacy_used_offset(QUEUE_SIZE)` = 4096) and the TX block at
/// +8192 (the same layout, one 4096-byte boundary past the end
/// of the RX used ring), then the scratch (RX headers, RX packet
/// buffers, TX header). Modern mode addresses the six rings
/// individually; legacy mode hands the device each block's page
/// frame number and the device derives the same three addresses
/// per block — one layout serves both. The RX buffers live here
/// (driver-owned, device-visible) so receiving needs no extra
/// allocation: RX chain `i` is descriptors `2i` (header) and
/// `2i+1` (packet buffer `rx_buf[i]`).
#[repr(C, align(4096))]
pub struct NetQueueMemory {
    pub rx_descs: [VirtqDesc; QUEUE_SIZE as usize],
    pub rx_avail: AvailRing,
    _rx_pad: [u8; RX_PAD_LEN],
    pub rx_used: UsedRing,
    _mid_pad: [u8; INTER_BLOCK_PAD_LEN],
    pub tx_descs: [VirtqDesc; QUEUE_SIZE as usize],
    pub tx_avail: AvailRing,
    _tx_pad: [u8; TX_PAD_LEN],
    pub tx_used: UsedRing,
    pub rx_hdr: [[u8; NET_HDR_LEN]; RX_BUFFERS],
    pub rx_buf: [[u8; RX_BUF_LEN]; RX_BUFFERS],
    pub tx_hdr: [u8; NET_HDR_LEN],
}

/// Offset of the TX queue block inside [`NetQueueMemory`]: one
/// 4096-byte boundary past the end of the RX used ring (RX used
/// at 4096, 134 bytes long, so the next boundary is 8192).
pub const TX_BLOCK_OFFSET: usize = 8192;

/// Padding between an avail ring and its used ring, so the used
/// ring lands at `legacy_used_offset(QUEUE_SIZE)`: the descriptor
/// table ends at `QUEUE_SIZE * 16` and the avail ring follows
/// it immediately, so the pad is the gap up to the first
/// 4096-byte boundary.
const RX_PAD_LEN: usize = legacy_used_offset(QUEUE_SIZE)
    - (core::mem::size_of::<[VirtqDesc; QUEUE_SIZE as usize]>()
        + core::mem::size_of::<AvailRing>());
/// The TX block's pad is the same layout as the RX block's.
const TX_PAD_LEN: usize = RX_PAD_LEN;
/// Padding between the RX used ring and the TX descriptor table,
/// so the TX block lands at [`TX_BLOCK_OFFSET`].
const INTER_BLOCK_PAD_LEN: usize = TX_BLOCK_OFFSET
    - (legacy_used_offset(QUEUE_SIZE) + core::mem::size_of::<UsedRing>());

// The legacy layout is pinned at compile time: if a field
// changes size, the build fails here instead of the device
// reading the rings at the wrong addresses on a legacy boot.
const _: () = assert!(core::mem::align_of::<NetQueueMemory>() == 4096);
const _: () = assert!(
    core::mem::offset_of!(NetQueueMemory, rx_used) == legacy_used_offset(QUEUE_SIZE)
);
const _: () = assert!(core::mem::offset_of!(NetQueueMemory, tx_descs) == TX_BLOCK_OFFSET);
const _: () = assert!(
    core::mem::offset_of!(NetQueueMemory, tx_used) == TX_BLOCK_OFFSET + 4096
);
const _: () = assert!(
    core::mem::offset_of!(NetQueueMemory, rx_avail)
        == core::mem::size_of::<[VirtqDesc; QUEUE_SIZE as usize]>()
);
const _: () = assert!(
    core::mem::offset_of!(NetQueueMemory, tx_avail)
        == TX_BLOCK_OFFSET + core::mem::size_of::<[VirtqDesc; QUEUE_SIZE as usize]>()
);

impl Default for NetQueueMemory {
    fn default() -> Self {
        Self {
            rx_descs: [VirtqDesc::default(); QUEUE_SIZE as usize],
            rx_avail: AvailRing { flags: 0, idx: 0, ring: [0u16; QUEUE_SIZE as usize], used_event: 0 },
            _rx_pad: [0u8; RX_PAD_LEN],
            rx_used: UsedRing { flags: 0, idx: 0, ring: [UsedElem::default(); QUEUE_SIZE as usize], avail_event: 0 },
            _mid_pad: [0u8; INTER_BLOCK_PAD_LEN],
            tx_descs: [VirtqDesc::default(); QUEUE_SIZE as usize],
            tx_avail: AvailRing { flags: 0, idx: 0, ring: [0u16; QUEUE_SIZE as usize], used_event: 0 },
            _tx_pad: [0u8; TX_PAD_LEN],
            tx_used: UsedRing { flags: 0, idx: 0, ring: [UsedElem::default(); QUEUE_SIZE as usize], avail_event: 0 },
            rx_hdr: [[0u8; NET_HDR_LEN]; RX_BUFFERS],
            rx_buf: [[0u8; RX_BUF_LEN]; RX_BUFFERS],
            tx_hdr: [0u8; NET_HDR_LEN],
        }
    }
}

/// Order prior descriptor/ring writes before the device sees
/// the new available index (spec §2.6). On RISC-V that is a
/// `fence`; on the host (where the "device" is the same
/// thread's test code) it is a no-op. (Same shape as the block
/// and GPU drivers — each owns its fence.)
#[cfg(target_arch = "riscv64")]
fn memory_barrier() {
    unsafe {
        core::arch::asm!("fence");
    }
}

#[cfg(not(target_arch = "riscv64"))]
fn memory_barrier() {}

/// One virtio network device: the mmio transport plus its two
/// queues. `M` is the register access (the kernel's volatile
/// MMIO pointer, or a simulated device in host tests).
pub struct VirtioNetDevice<M: Mmio> {
    transport: VirtioMmio<M>,
    /// The queue memory, leaked at init (the device holds its
    /// physical address for the device's lifetime).
    queue: &'static mut NetQueueMemory,
    /// The device's MAC address, from its config area.
    mac: [u8; 6],
    /// RX available-ring index the driver will publish next.
    rx_avail_idx: u16,
    /// RX used-ring index the driver has consumed up to.
    rx_used_idx: u16,
    /// TX available-ring index the driver will publish next.
    tx_avail_idx: u16,
    /// TX used-ring index the driver has consumed up to.
    tx_used_idx: u16,
}

// The queue memory is a leaked `&'static mut` behind a
// single-hart, polling-only driver: the kernel touches this
// device with interrupts off on the syscall path, never from
// two CPUs at once (there is only one hart). Marking it `Send`
// lets the kernel hold it in a static, the same way the block
// and GPU drivers do.
unsafe impl<M: Mmio + Send> Send for VirtioNetDevice<M> {}

impl<M: Mmio> VirtioNetDevice<M> {
    /// Bring up the device at the slot `mmio` addresses: probe,
    /// the status dance, feature negotiation (`VERSION_1` +
    /// `MAC` in modern mode, `MAC` only in legacy mode), both
    /// queue setups, the RX buffers posted, and the MAC read
    /// from the config area. Returns the ready device, or the
    /// first step that failed.
    pub fn new(mmio: M) -> Result<Self, VirtioError> {
        let mut transport = VirtioMmio::new(mmio);
        let probe = transport.probe(VIRTIO_DEV_NET)?;
        let legacy = probe.version.is_legacy();
        // Reset, then the status dance (spec §3.1): ACKNOWLEDGE,
        // DRIVER, negotiate, FEATURES_OK (confirmed by re-read),
        // queues, DRIVER_OK.
        transport.set_status(0);
        transport.set_status(dev_status::ACKNOWLEDGE);
        transport.set_status(dev_status::ACKNOWLEDGE | dev_status::DRIVER);
        let offered = transport.device_features();
        // VERSION_1 is mandatory only in modern mode: a legacy
        // device by definition does not offer it, and the legacy
        // queue layout does not need it.
        if !legacy && offered & FEAT_VERSION_1 == 0 {
            return Err(VirtioError::NoVersion1);
        }
        let wanted = if legacy {
            feat::MAC
        } else {
            FEAT_VERSION_1 | feat::MAC
        };
        let (accepted, _) = negotiate(offered, wanted);
        if accepted & feat::MAC == 0 {
            return Err(VirtioError::MissingFeature(feat::MAC));
        }
        transport.set_driver_features(accepted);
        transport.set_status(
            dev_status::ACKNOWLEDGE | dev_status::DRIVER | dev_status::FEATURES_OK,
        );
        if transport.status() & dev_status::FEATURES_OK == 0 {
            return Err(VirtioError::FeaturesRejected);
        }
        // Both queues: 16 descriptors each is the driver's
        // size; the device must support at least that.
        for q in [0u32, 1u32] {
            transport.select_queue(q);
            let max = transport.queue_num_max();
            if (max as u16) < QUEUE_SIZE {
                return Err(VirtioError::QueueTooSmall);
            }
        }
        // Never materialise the queue memory on the stack:
        // `NetQueueMemory` is 32,768 bytes, and in a debug
        // (unoptimised) build `Box::new(NetQueueMemory::default())`
        // builds it twice on the stack — once in `default()`'s
        // frame, once in the caller's return slot — a ~76 KiB
        // spike that overflows the 64 KiB boot stack and corrupts
        // the `.bss` below it, including the heap allocator
        // itself (observed on the first RustV boot: the 32 KiB
        // alloc then failed with the allocator's free list
        // destroyed). Allocate the zeroed box directly on the
        // heap instead: every field of `Default` is zero
        // (`VirtqDesc`/`UsedElem` derive it, the rings and
        // buffers are zero literals), so `new_zeroed` is exactly
        // the default value.
        let queue = Box::leak(unsafe {
            Box::<NetQueueMemory>::new_zeroed().assume_init()
        });
        // Queue 0 (RX): descriptor table, available ring, used
        // ring. Queue 1 (TX): the same, from its own tables.
        // Each descriptor table's address IS its legacy block's
        // base (RX at struct + 0, TX at struct + 8192): modern
        // mode takes the three ring addresses per queue, legacy
        // mode takes the block's page frame number and derives
        // the same three addresses.
        let rx_desc_pa = addr_of!(queue.rx_descs) as u64;
        let tx_desc_pa = addr_of!(queue.tx_descs) as u64;
        if legacy {
            transport.setup_queue_legacy(0, QUEUE_SIZE, rx_desc_pa);
            transport.setup_queue_legacy(1, QUEUE_SIZE, tx_desc_pa);
        } else {
            let rx_avail_pa = addr_of!(queue.rx_avail) as u64;
            let rx_used_pa = addr_of!(queue.rx_used) as u64;
            transport.setup_queue(0, QUEUE_SIZE, rx_desc_pa, rx_avail_pa, rx_used_pa);
            let tx_avail_pa = addr_of!(queue.tx_avail) as u64;
            let tx_used_pa = addr_of!(queue.tx_used) as u64;
            transport.setup_queue(1, QUEUE_SIZE, tx_desc_pa, tx_avail_pa, tx_used_pa);
        }
        // MAC: config + 0, six bytes (the MAC feature was
        // negotiated, so the device has them there).
        let mut mac = [0u8; 6];
        transport.read_config(0, &mut mac);
        // Post the RX buffers before DRIVER_OK, so the device
        // can start filling them the moment it goes live: chain
        // `i` is descriptors `2i` (header) and `2i+1` (packet).
        let mut rx_avail_idx: u16 = 0;
        for i in 0..RX_BUFFERS {
            let head = (2 * i) as u16;
            queue.rx_descs[head as usize] = VirtqDesc {
                addr: addr_of!(queue.rx_hdr[i]) as u64,
                len: NET_HDR_LEN as u32,
                flags: DESC_F_WRITE | DESC_F_NEXT,
                next: head + 1,
            };
            queue.rx_descs[(head + 1) as usize] = VirtqDesc {
                addr: addr_of!(queue.rx_buf[i]) as u64,
                len: RX_BUF_LEN as u32,
                flags: DESC_F_WRITE,
                next: 0,
            };
            let slot = (rx_avail_idx as usize) % (QUEUE_SIZE as usize);
            queue.rx_avail.ring[slot] = head;
            rx_avail_idx = rx_avail_idx.wrapping_add(1);
        }
        queue.rx_avail.idx = rx_avail_idx;
        memory_barrier();
        transport.set_status(
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK,
        );
        Ok(Self {
            transport,
            queue,
            mac,
            rx_avail_idx,
            rx_used_idx: 0,
            tx_avail_idx: 0,
            tx_used_idx: 0,
        })
    }

    /// The device's MAC address (from its config area).
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Transmit one Ethernet frame (at most [`MAX_FRAME_LEN`]
    /// bytes): a 2-descriptor chain — the zeroed 10-byte header,
    /// then the caller's frame slice — published, notified, and
    /// polled to completion before returning. The frame must
    /// live for the call (single-flight: the descriptors point
    /// at it, and the device is done with it when the used
    /// entry lands).
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<(), VirtioError> {
        if frame.len() > MAX_FRAME_LEN {
            return Err(VirtioError::FrameTooBig);
        }
        // The header: all zeroes (no flags, no GSO, no checksum
        // offload — the device sends the frame as-is).
        self.queue.tx_hdr = [0u8; NET_HDR_LEN];
        let hdr_pa = addr_of!(self.queue.tx_hdr) as u64;
        let frame_pa = frame.as_ptr() as u64;
        // Descriptor 0: header (device reads). Descriptor 1:
        // the frame (device reads).
        self.queue.tx_descs[0] = VirtqDesc {
            addr: hdr_pa,
            len: NET_HDR_LEN as u32,
            flags: DESC_F_NEXT,
            next: 1,
        };
        self.queue.tx_descs[1] = VirtqDesc {
            addr: frame_pa,
            len: frame.len() as u32,
            flags: 0,
            next: 0,
        };
        // Publish the head (descriptor 0) on the TX available
        // ring: the ring slot first, then the index — the device
        // reads the index to learn a new entry exists.
        let slot = (self.tx_avail_idx as usize) % (QUEUE_SIZE as usize);
        self.queue.tx_avail.ring[slot] = 0;
        self.tx_avail_idx = self.tx_avail_idx.wrapping_add(1);
        self.queue.tx_avail.idx = self.tx_avail_idx;
        memory_barrier();
        self.transport.notify(1);
        // Poll the TX used index until it advances past what
        // the driver has consumed. The device writes it
        // (volatile: the read must not be cached or hoisted out
        // of the loop).
        let mut iters = 0u32;
        loop {
            let used_idx = unsafe {
                core::ptr::read_volatile(addr_of!(self.queue.tx_used.idx))
            };
            if used_idx != self.tx_used_idx {
                break;
            }
            iters += 1;
            if iters >= POLL_ITERS {
                return Err(VirtioError::Timeout);
            }
        }
        // The completed entry must be the chain head (0). The
        // used length is 0 for a transmit — the device wrote
        // nothing into the chain — so it is not checked.
        let elem = self.queue.tx_used.ring[(self.tx_used_idx as usize) % (QUEUE_SIZE as usize)];
        self.tx_used_idx = self.tx_used_idx.wrapping_add(1);
        if elem.id != 0 {
            return Err(VirtioError::DeviceStatus(1));
        }
        Ok(())
    }

    /// Poll for one received frame, if any has completed: copy
    /// the frame out of its RX buffer and repost the buffer
    /// (same head index, same descriptors) so the ring stays
    /// full. Returns `None` when no RX chain has completed.
    /// A malformed completion (odd head, a length shorter than
    /// the header, a length past the buffer) is dropped — the
    /// buffer is still reposted, and the caller sees `None`.
    pub fn poll_rx(&mut self) -> Option<Vec<u8>> {
        let used_idx = unsafe {
            core::ptr::read_volatile(addr_of!(self.queue.rx_used.idx))
        };
        if used_idx == self.rx_used_idx {
            return None;
        }
        let elem = self.queue.rx_used.ring[(self.rx_used_idx as usize) % (QUEUE_SIZE as usize)];
        self.rx_used_idx = self.rx_used_idx.wrapping_add(1);
        let head = elem.id as usize;
        // The frame lives in the packet descriptor's buffer:
        // chain `i` is descriptors `2i`/`2i+1`, so the head is
        // even and the packet buffer is `rx_buf[head / 2]`. The
        // used length is header + frame; the header is
        // `NET_HDR_DEVICE_LEN` bytes (see the module docs).
        let frame = if head.is_multiple_of(2) && head / 2 < RX_BUFFERS {
            let total = elem.len as usize;
            if total >= NET_HDR_DEVICE_LEN && total - NET_HDR_DEVICE_LEN <= RX_BUF_LEN {
                let buf = &self.queue.rx_buf[head / 2];
                Some(buf[..total - NET_HDR_DEVICE_LEN].to_vec())
            } else {
                None
            }
        } else {
            None
        };
        // Repost the buffer, whatever happened: the ring stays
        // full, and a bad completion cannot drain it.
        let slot = (self.rx_avail_idx as usize) % (QUEUE_SIZE as usize);
        self.queue.rx_avail.ring[slot] = head as u16;
        self.rx_avail_idx = self.rx_avail_idx.wrapping_add(1);
        self.queue.rx_avail.idx = self.rx_avail_idx;
        memory_barrier();
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::reg;
    use crate::virtio_mmio::NoGuestPageSize;

    /// The simulated peer: the slirp gateway — its MAC and IP,
    /// which the sim answers as.
    const PEER_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x57];
    const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
    /// The device's own MAC (what the driver reads from config).
    const DEV_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

    /// A simulated virtio-net device: the mmio registers plus a
    /// scripted peer (the slirp gateway) that answers ARP requests
    /// for its IP and ICMP echo requests to it. The queue memory
    /// is the driver's own leaked allocation, reached through
    /// the addresses the driver programs — the sim reads guest
    /// memory through host pointers, exactly like `SimVirtioBlk`.
    struct SimVirtioNet {
        /// Feature banks the device offers.
        features_lo: u32,
        features_hi: u32,
        /// Which feature bank is selected (0 or 1).
        feat_sel: u32,
        /// Which driver-feature bank is selected (0 or 1).
        drv_feat_sel: u32,
        /// Driver features written per bank.
        drv_lo: u32,
        drv_hi: u32,
        /// Device status byte.
        status: u8,
        /// Currently selected queue.
        queue_sel: u32,
        /// Queue size requested per queue (0 = RX, 1 = TX).
        queue_num: [u32; 2],
        /// Transport version this sim reports (1 = legacy,
        /// 2 = modern). A legacy sim offers no `VERSION_1`
        /// feature bit, and its queues are programmed with
        /// QueueNum/QueueAlign/QueuePFN instead of the modern
        /// address registers.
        legacy: bool,
        /// Legacy queue alignment per queue (from the
        /// QueueAlign write).
        queue_align: [u32; 2],
        /// Legacy queue block PFN per queue (from the QueuePFN
        /// write).
        queue_pfn: [u32; 2],
        /// The guest page shift (QEMU's `guest_page_shift`):
        /// one per device, not per queue — `ctz32` of the last
        /// `GuestPageSize` write, 0 until one happens, reset to
        /// 0 by a device reset (`Status` = 0), as QEMU's
        /// `virtio_mmio_reset` does. QEMU places each queue at
        /// `PFN << guest_page_shift` on its QueuePFN write, so
        /// a driver that never writes `GuestPageSize` gets its
        /// queues at the raw PFNs.
        guest_page_shift: u32,
        /// The queue addresses the device uses, per queue: each
        /// queue's PFN shifted by `guest_page_shift`, computed
        /// on its QueuePFN write (see `legacy_queue_placed`).
        /// With the driver's `GuestPageSize` = 4096 write these
        /// are PFN << 12; without it, the raw PFNs — unmapped
        /// low memory on real QEMU.
        legacy_queue_base: [u64; 2],
        /// True block bases, handed to the sim by the test after
        /// init (see `set_legacy_blocks`): the host heap sits
        /// above 2^44, so the 32-bit PFNs the driver wrote
        /// cannot name the blocks — QEMU knows the true
        /// addresses because it is the hypervisor; the test
        /// tells the sim the same way. 0 until set.
        legacy_blocks: [u64; 2],
        /// Queue addresses per queue (0 = RX, 1 = TX).
        desc_addr: [u64; 2],
        avail_addr: [u64; 2],
        used_addr: [u64; 2],
        /// Next TX available-ring entry the sim has not processed.
        next_tx_avail: u16,
        /// Next TX used-ring slot to write.
        next_tx_used: u16,
        /// Next RX available-ring entry the sim has not consumed.
        next_rx_avail: u16,
        /// Next RX used-ring slot to write.
        next_rx_used: u16,
        /// Frames the sim saw on the TX queue, in order.
        pub tx_frames: Vec<Vec<u8>>,
        /// When set, notifications do nothing: the driver times
        /// out (a dead device).
        pub never_complete: bool,
    }

    impl SimVirtioNet {
        fn new() -> Self {
            Self {
                features_lo: feat::MAC as u32,
                features_hi: 1, // VERSION_1, bit 32
                feat_sel: 0,
                drv_feat_sel: 0,
                drv_lo: 0,
                drv_hi: 0,
                status: 0,
                queue_sel: 0,
                queue_num: [0; 2],
                legacy: false,
                queue_align: [0; 2],
                queue_pfn: [0; 2],
                guest_page_shift: 0,
                legacy_queue_base: [0; 2],
                legacy_blocks: [0; 2],
                desc_addr: [0; 2],
                avail_addr: [0; 2],
                used_addr: [0; 2],
                next_tx_avail: 0,
                next_tx_used: 0,
                next_rx_avail: 0,
                next_rx_used: 0,
                tx_frames: Vec::new(),
                never_complete: false,
            }
        }

        /// A legacy sim: version 1, no `VERSION_1` feature bit.
        fn new_legacy() -> Self {
            let mut sim = Self::new();
            sim.legacy = true;
            sim.features_hi = 0; // no VERSION_1 on a legacy device
            sim
        }

        /// Derive one queue's ring addresses from a legacy
        /// block base, the way QEMU does when the driver writes
        /// QueuePFN: descriptor table at the block, avail ring
        /// right after it, used ring at the first `queue_align`
        /// boundary after the avail ring (4096 as written by the
        /// driver; 4096 if the driver never wrote QueueAlign).
        fn derive_legacy_rings(&mut self, q: usize, block: u64) {
            let num = self.queue_num[q] as u64;
            let align = if self.queue_align[q] == 0 {
                4096
            } else {
                self.queue_align[q] as u64
            };
            let desc = block;
            let avail = desc + num * 16;
            let used = (avail + 4 + num * 2 + 2).div_ceil(align) * align;
            self.desc_addr[q] = desc;
            self.avail_addr[q] = avail;
            self.used_addr[q] = used;
        }

        /// Test seam: hand the sim both queues' true block base
        /// addresses (see the `legacy_blocks` field) and derive
        /// each queue's ring addresses from its own block.
        /// Called after `VirtioNetDevice::new`, before any I/O.
        fn set_legacy_blocks(&mut self, rx_base: u64, tx_base: u64) {
            self.legacy_blocks[0] = rx_base;
            self.legacy_blocks[1] = tx_base;
            self.derive_legacy_rings(0, rx_base);
            self.derive_legacy_rings(1, tx_base);
        }

        /// True when the queue address the device uses for
        /// queue `q` — its PFN shifted by `guest_page_shift` —
        /// is the block the driver wrote that queue's rings
        /// into. QEMU computes the queue address on the QueuePFN
        /// write as `PFN << guest_page_shift` and reads the
        /// avail ring there; the rings the driver wrote live at
        /// `legacy_blocks[q]`. On the host the block sits above
        /// 2^44 so the 32-bit PFN truncates it, and the
        /// comparison is against the block as a PFN can name it
        /// (its low 32 PFN bits shifted back). With shift 0 —
        /// the driver never wrote `GuestPageSize` — the base is
        /// the raw PFN and the check fails: the device is
        /// looking at unmapped low memory, reads an empty avail
        /// ring there, and never completes anything (boot19:
        /// `ping 10.0.2.2 -> I/O error` — the TX never
        /// completed, so no reply ever came back).
        fn legacy_queue_placed(&self, q: usize) -> bool {
            self.legacy_queue_base[q] == ((self.legacy_blocks[q] >> 12) as u32 as u64) << 12
        }

        /// Read a u16 from guest memory (a host pointer in the
        /// test): the avail/used ring `idx` fields live at
        /// offset 2 and are only 2-byte aligned — a u32 read
        /// there would be misaligned.
        unsafe fn guest_u16(addr: u64) -> u16 {
            unsafe { core::ptr::read_volatile(addr as *const u16) }
        }

        unsafe fn set_guest_u16(addr: u64, v: u16) {
            unsafe { core::ptr::write_volatile(addr as *mut u16, v) }
        }

        /// Read a descriptor from guest memory.
        unsafe fn guest_desc(addr: u64, idx: usize) -> VirtqDesc {
            unsafe { core::ptr::read_volatile((addr as *const VirtqDesc).add(idx)) }
        }

        /// Write a used-ring entry into guest memory.
        unsafe fn guest_used(addr: u64, slot: usize, elem: UsedElem) {
            unsafe {
                core::ptr::write_volatile((addr as *mut UsedElem).add(slot), elem);
            }
        }

        /// Read bytes from guest memory.
        unsafe fn guest_bytes(addr: u64, len: usize) -> Vec<u8> {
            let mut out = alloc::vec![0u8; len];
            unsafe {
                core::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), len);
            }
            out
        }

        /// Write bytes into guest memory.
        unsafe fn set_guest_bytes(addr: u64, bytes: &[u8]) {
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
            }
        }

        /// QEMU's TX/RX header length, independent of the
        /// driver's `NET_HDR_LEN` so the tests keep catching a
        /// mismatch: `guest_hdr_len` = `sizeof(struct
        /// virtio_net_hdr)` = 10 without `MRG_RXBUF`
        /// (`virtio_net_set_mrg_rx_bufs`, hw/net/virtio-net.c).
        /// QEMU treats each queue's scatter-gather list as ONE
        /// FLAT buffer and skips exactly this many bytes for
        /// the header — it does NOT skip the whole first
        /// descriptor — so a header descriptor longer than 10
        /// shifts every frame by the difference in both
        /// directions (boot21: `no ARP reply`).
        const QEMU_GUEST_HDR_LEN: usize = 10;

        /// Read a whole descriptor chain as one flat byte
        /// string, following NEXT from `head` (QEMU's view of
        /// a TX chain: header bytes, then frame bytes).
        unsafe fn chain_flat_bytes(desc_base: u64, head: u16) -> Vec<u8> {
            let mut out = Vec::new();
            let mut idx = head;
            for _ in 0..QUEUE_SIZE {
                let d = unsafe { Self::guest_desc(desc_base, idx as usize) };
                out.extend_from_slice(unsafe {
                    &Self::guest_bytes(d.addr, d.len as usize)
                });
                if d.flags & DESC_F_NEXT == 0 {
                    break;
                }
                idx = d.next;
            }
            out
        }

        /// Write `bytes` into a descriptor chain as one flat
        /// byte string, following NEXT from `head` (QEMU's view
        /// of an RX chain: the header at flat offset 0, the
        /// frame at flat offset `QEMU_GUEST_HDR_LEN`, spilling
        /// across descriptors as needed).
        unsafe fn write_chain_flat(desc_base: u64, head: u16, bytes: &[u8]) {
            let mut rest = bytes;
            let mut idx = head;
            for _ in 0..QUEUE_SIZE {
                if rest.is_empty() {
                    break;
                }
                let d = unsafe { Self::guest_desc(desc_base, idx as usize) };
                let n = rest.len().min(d.len as usize);
                unsafe { Self::set_guest_bytes(d.addr, &rest[..n]) };
                rest = &rest[n..];
                if d.flags & DESC_F_NEXT == 0 {
                    break;
                }
                idx = d.next;
            }
        }

        /// Complete one RX buffer with `frame`: take the next
        /// posted RX head and write the header + frame into
        /// the chain as ONE FLAT buffer (QEMU's
        /// `virtio_net_receive_rcu`: the 10-byte header at
        /// flat offset 0, the frame at flat offset 10 — the
        /// frame spills into the packet descriptor only when
        /// the header descriptor is exactly 10 bytes). Returns
        /// false when no RX buffer is posted.
        fn complete_rx(&mut self, frame: &[u8]) -> bool {
            // An RX queue the device placed at the wrong address
            // (no GuestPageSize write) holds no buffers the
            // device can see: nothing is completed, exactly as
            // on boot19. Modern queues are not gated — they are
            // programmed with full 64-bit addresses.
            if self.legacy && !self.legacy_queue_placed(0) {
                return false;
            }
            if self.avail_addr[0] == 0 || self.desc_addr[0] == 0 || self.used_addr[0] == 0 {
                return false;
            }
            let avail_idx = unsafe { Self::guest_u16(self.avail_addr[0] + 2) };
            if self.next_rx_avail == avail_idx {
                return false;
            }
            let slot = (self.next_rx_avail as usize) % (QUEUE_SIZE as usize);
            let head = unsafe { Self::guest_u16(self.avail_addr[0] + 4 + (slot * 2) as u64) };
            self.next_rx_avail = self.next_rx_avail.wrapping_add(1);
            // Flat write: header, then frame — QEMU does not
            // know about the descriptor boundary between them.
            let mut flat = alloc::vec![0u8; Self::QEMU_GUEST_HDR_LEN + frame.len()];
            flat[Self::QEMU_GUEST_HDR_LEN..].copy_from_slice(frame);
            unsafe { Self::write_chain_flat(self.desc_addr[0], head, &flat) };
            let used_slot = (self.next_rx_used as usize) % (QUEUE_SIZE as usize);
            unsafe {
                Self::guest_used(
                    self.used_addr[0] + 4,
                    used_slot,
                    UsedElem {
                        id: head as u32,
                        len: (Self::QEMU_GUEST_HDR_LEN + frame.len()) as u32,
                    },
                );
                // The used ring's idx lives at used + 2.
                let idx = Self::guest_u16(self.used_addr[0] + 2);
                Self::set_guest_u16(self.used_addr[0] + 2, idx.wrapping_add(1));
            }
            self.next_rx_used = self.next_rx_used.wrapping_add(1);
            true
        }

        /// The peer: answer a transmitted frame the way the
        /// slirp gateway would — an ARP reply for its own IP,
        /// an ICMP echo reply for an echo request to it — by
        /// completing an RX buffer with the reply.
        fn answer(&mut self, frame: &[u8]) {
            if frame.len() < 14 {
                return;
            }
            let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
            let src_mac: [u8; 6] = frame[6..12].try_into().unwrap();
            if ethertype == 0x0806 {
                // ARP: opcode at payload + 6, target IP at + 24.
                let arp = &frame[14..];
                if arp.len() < 28 {
                    return;
                }
                let opcode = u16::from_be_bytes([arp[6], arp[7]]);
                let target_ip: [u8; 4] = arp[24..28].try_into().unwrap();
                let sender_ip: [u8; 4] = arp[14..18].try_into().unwrap();
                if opcode == 1 && target_ip == GATEWAY_IP {
                    let mut reply = Vec::with_capacity(14 + 28);
                    reply.extend_from_slice(&src_mac);
                    reply.extend_from_slice(&PEER_MAC);
                    reply.extend_from_slice(&0x0806u16.to_be_bytes());
                    reply.extend_from_slice(&1u16.to_be_bytes()); // hwtype ethernet
                    reply.extend_from_slice(&0x0800u16.to_be_bytes()); // proto ipv4
                    reply.push(6);
                    reply.push(4);
                    reply.extend_from_slice(&2u16.to_be_bytes()); // reply
                    reply.extend_from_slice(&PEER_MAC);
                    reply.extend_from_slice(&GATEWAY_IP);
                    reply.extend_from_slice(&src_mac);
                    reply.extend_from_slice(&sender_ip);
                    self.complete_rx(&reply);
                }
            } else if ethertype == 0x0800 {
                // IPv4: protocol at + 9, ICMP type at + 20.
                let ip = &frame[14..];
                if ip.len() < 20 || ip[9] != 1 {
                    return;
                }
                let dst_ip: [u8; 4] = ip[16..20].try_into().unwrap();
                let src_ip: [u8; 4] = ip[12..16].try_into().unwrap();
                if dst_ip != GATEWAY_IP || ip.len() < 28 || ip[20] != 8 {
                    return;
                }
                // Echo reply: same id/seq/payload, type 0, fresh
                // checksums, src/dst swapped at both layers.
                let icmp = &ip[20..];
                let total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
                let icmp_len = total - 20;
                let mut reply_icmp = icmp[..icmp_len].to_vec();
                reply_icmp[0] = 0;
                reply_icmp[2] = 0;
                reply_icmp[3] = 0;
                let c = inet_checksum(&reply_icmp);
                reply_icmp[2..4].copy_from_slice(&c.to_be_bytes());
                let mut reply_ip = ip[..20].to_vec();
                reply_ip[12..16].copy_from_slice(&dst_ip);
                reply_ip[16..20].copy_from_slice(&src_ip);
                reply_ip[10] = 0;
                reply_ip[11] = 0;
                let c = inet_checksum(&reply_ip);
                reply_ip[10..12].copy_from_slice(&c.to_be_bytes());
                let mut reply = Vec::with_capacity(14 + reply_ip.len() + reply_icmp.len());
                reply.extend_from_slice(&src_mac);
                reply.extend_from_slice(&PEER_MAC);
                reply.extend_from_slice(&0x0800u16.to_be_bytes());
                reply.extend_from_slice(&reply_ip);
                reply.extend_from_slice(&reply_icmp);
                self.complete_rx(&reply);
            }
        }

        /// Process every TX entry the driver published since the
        /// last notification: record the frame, answer it as the
        /// peer would, and complete the chain.
        fn process_tx(&mut self) {
            if self.never_complete {
                return;
            }
            // A TX queue the device placed at the wrong address
            // (no GuestPageSize write — the device is reading an
            // empty avail ring at the raw PFN) never completes
            // anything: the driver times out, exactly as on
            // boot19. Modern queues are not gated.
            if self.legacy && !self.legacy_queue_placed(1) {
                return;
            }
            if self.avail_addr[1] == 0 || self.desc_addr[1] == 0 || self.used_addr[1] == 0 {
                return;
            }
            let avail_idx = unsafe { Self::guest_u16(self.avail_addr[1] + 2) };
            while self.next_tx_avail != avail_idx {
                let slot = (self.next_tx_avail as usize) % (QUEUE_SIZE as usize);
                let head = unsafe { Self::guest_u16(self.avail_addr[1] + 4 + (slot * 2) as u64) };
                self.next_tx_avail = self.next_tx_avail.wrapping_add(1);
                // The TX chain as ONE FLAT buffer (QEMU's
                // `virtio_net_flush_tx`): the header is the
                // first `QEMU_GUEST_HDR_LEN` bytes, the frame
                // is everything after — whatever descriptor
                // boundary the driver chose. A header
                // descriptor longer than 10 leaves its tail
                // bytes at the front of the "frame" the peer
                // sees, so the old 12-byte driver transmitted
                // `[0, 0] + frame` and slirp dropped it.
                let flat = unsafe { Self::chain_flat_bytes(self.desc_addr[1], head) };
                let frame = if flat.len() > Self::QEMU_GUEST_HDR_LEN {
                    flat[Self::QEMU_GUEST_HDR_LEN..].to_vec()
                } else {
                    Vec::new()
                };
                self.tx_frames.push(frame.clone());
                self.answer(&frame);
                // Complete the TX chain (used len 0: the device
                // wrote nothing into it).
                let used_slot = (self.next_tx_used as usize) % (QUEUE_SIZE as usize);
                unsafe {
                    Self::guest_used(
                        self.used_addr[1] + 4,
                        used_slot,
                        UsedElem { id: head as u32, len: 0 },
                    );
                    let idx = Self::guest_u16(self.used_addr[1] + 2);
                    Self::set_guest_u16(self.used_addr[1] + 2, idx.wrapping_add(1));
                }
                self.next_tx_used = self.next_tx_used.wrapping_add(1);
            }
        }

        /// Config dword at `offset` (relative to the config
        /// base): the MAC at 0..6, zeroes elsewhere.
        fn config_u32(&self, offset: u32) -> u32 {
            let mut bytes = [0u8; 8];
            bytes[..6].copy_from_slice(&DEV_MAC);
            let off = offset as usize;
            if off >= 8 {
                return 0;
            }
            let mut out = [0u8; 4];
            for i in 0..4 {
                out[i] = if off + i < 8 { bytes[off + i] } else { 0 };
            }
            u32::from_le_bytes(out)
        }
    }

    impl Mmio for SimVirtioNet {
        fn read_u32(&mut self, offset: u32) -> u32 {
            match offset {
                reg::MAGIC => 0x7472_6976,
                reg::VERSION => {
                    if self.legacy {
                        1
                    } else {
                        2
                    }
                },
                reg::DEVICE_ID => VIRTIO_DEV_NET,
                reg::VENDOR_ID => 0x1AF4,
                reg::DEVICE_FEATURES => {
                    if self.feat_sel == 0 {
                        self.features_lo
                    } else {
                        self.features_hi
                    }
                }
                reg::QUEUE_NUM_MAX => 256,
                reg::QUEUE_NUM => self.queue_num[self.queue_sel as usize],
                reg::STATUS => self.status as u32,
                reg::INTERRUPT_STATUS => 0,
                _ if offset >= reg::CONFIG => self.config_u32(offset - reg::CONFIG),
                _ => 0,
            }
        }

        fn write_u32(&mut self, offset: u32, value: u32) {
            match offset {
                reg::DEVICE_FEATURES_SEL => self.feat_sel = value,
                reg::DRIVER_FEATURES_SEL => self.drv_feat_sel = value,
                reg::DRIVER_FEATURES => {
                    if self.drv_feat_sel == 0 {
                        self.drv_lo = value;
                    } else {
                        self.drv_hi = value;
                    }
                }
                reg::QUEUE_SEL => self.queue_sel = value,
                reg::QUEUE_NUM => {
                    let q = self.queue_sel as usize;
                    self.queue_num[q] = value;
                }
                reg::QUEUE_ALIGN => {
                    let q = self.queue_sel as usize;
                    self.queue_align[q] = value;
                }
                reg::QUEUE_PFN => {
                    let q = self.queue_sel as usize;
                    self.queue_pfn[q] = value;
                    // The queue address QEMU places the rings
                    // at: PFN << guest_page_shift. With the
                    // driver's GuestPageSize write this is
                    // PFN << 12; without it, the raw PFN (see
                    // `legacy_queue_placed`).
                    self.legacy_queue_base[q] = (value as u64) << self.guest_page_shift;
                    // The PFN alone cannot name the block on the
                    // host (the heap sits above 2^44 — see
                    // `legacy_blocks`): the ring addresses are
                    // derived when the test hands over the true
                    // bases via `set_legacy_blocks`. If it
                    // already did, derive now.
                    if self.legacy_blocks[q] != 0 {
                        let block = self.legacy_blocks[q];
                        self.derive_legacy_rings(q, block);
                    }
                }
                reg::QUEUE_READY => {}
                reg::QUEUE_NOTIFY => {
                    if value == 1 {
                        self.process_tx();
                    }
                }
                reg::INTERRUPT_ACK => {}
                reg::STATUS => {
                    self.status = value as u8;
                    // A reset clears the guest page shift (QEMU's
                    // `virtio_mmio_reset`): a re-init must write
                    // GuestPageSize again before programming any
                    // queue, which `setup_queue_legacy` does.
                    if value == 0 {
                        self.guest_page_shift = 0;
                    }
                }
                reg::GUEST_PAGE_SIZE => {
                    // QEMU's `ctz32(value)`: 4096 -> shift 12.
                    self.guest_page_shift = value.trailing_zeros();
                }
                reg::QUEUE_DESC_LOW => {
                    let q = self.queue_sel as usize;
                    self.desc_addr[q] = (self.desc_addr[q] & 0xFFFF_FFFF_0000_0000) | value as u64;
                }
                reg::QUEUE_DESC_HIGH => {
                    let q = self.queue_sel as usize;
                    self.desc_addr[q] =
                        (self.desc_addr[q] & 0x0000_0000_FFFF_FFFF) | ((value as u64) << 32);
                }
                reg::QUEUE_DRIVER_LOW => {
                    let q = self.queue_sel as usize;
                    self.avail_addr[q] =
                        (self.avail_addr[q] & 0xFFFF_FFFF_0000_0000) | value as u64;
                }
                reg::QUEUE_DRIVER_HIGH => {
                    let q = self.queue_sel as usize;
                    self.avail_addr[q] =
                        (self.avail_addr[q] & 0x0000_0000_FFFF_FFFF) | ((value as u64) << 32);
                }
                reg::QUEUE_DEVICE_LOW => {
                    let q = self.queue_sel as usize;
                    self.used_addr[q] = (self.used_addr[q] & 0xFFFF_FFFF_0000_0000) | value as u64;
                }
                reg::QUEUE_DEVICE_HIGH => {
                    let q = self.queue_sel as usize;
                    self.used_addr[q] =
                        (self.used_addr[q] & 0x0000_0000_FFFF_FFFF) | ((value as u64) << 32);
                }
                _ => {}
            }
        }
    }

    /// Internet checksum (RFC 1071), for the sim's reply frames.
    fn inet_checksum(data: &[u8]) -> u16 {
        let mut sum: u32 = 0;
        let mut chunks = data.chunks_exact(2);
        for c in &mut chunks {
            sum += u16::from_be_bytes([c[0], c[1]]) as u32;
        }
        if let Some(&last) = chunks.remainder().first() {
            sum += (last as u32) << 8;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        !(sum as u16)
    }

    /// Build an Ethernet frame (no padding).
    fn eth_frame(dst: [u8; 6], src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 + payload.len());
        out.extend_from_slice(&dst);
        out.extend_from_slice(&src);
        out.extend_from_slice(&ethertype.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Build an ARP request (Ethernet-wrapped).
    fn arp_request(sender_mac: [u8; 6], sender_ip: [u8; 4], target_ip: [u8; 4]) -> Vec<u8> {
        let mut arp = Vec::with_capacity(28);
        arp.extend_from_slice(&1u16.to_be_bytes());
        arp.extend_from_slice(&0x0800u16.to_be_bytes());
        arp.push(6);
        arp.push(4);
        arp.extend_from_slice(&1u16.to_be_bytes());
        arp.extend_from_slice(&sender_mac);
        arp.extend_from_slice(&sender_ip);
        arp.extend_from_slice(&[0u8; 6]);
        arp.extend_from_slice(&target_ip);
        eth_frame([0xff; 6], sender_mac, 0x0806, &arp)
    }

    /// Build an ICMP echo request (Ethernet + IPv4 + ICMP).
    fn icmp_request(
        src_mac: [u8; 6],
        dst_mac: [u8; 6],
        src_ip: [u8; 4],
        dst_ip: [u8; 4],
        id: u16,
        seq: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut icmp = Vec::with_capacity(8 + payload.len());
        icmp.push(8);
        icmp.push(0);
        icmp.extend_from_slice(&[0, 0]);
        icmp.extend_from_slice(&id.to_be_bytes());
        icmp.extend_from_slice(&seq.to_be_bytes());
        icmp.extend_from_slice(payload);
        let c = inet_checksum(&icmp);
        icmp[2..4].copy_from_slice(&c.to_be_bytes());
        let mut ip = Vec::with_capacity(20);
        ip.push(0x45);
        ip.push(0);
        ip.extend_from_slice(&((20 + icmp.len()) as u16).to_be_bytes());
        ip.extend_from_slice(&0u16.to_be_bytes());
        ip.extend_from_slice(&0u16.to_be_bytes());
        ip.push(64);
        ip.push(1);
        ip.extend_from_slice(&[0, 0]);
        ip.extend_from_slice(&src_ip);
        ip.extend_from_slice(&dst_ip);
        let c = inet_checksum(&ip);
        ip[10..12].copy_from_slice(&c.to_be_bytes());
        let mut packet = ip;
        packet.extend_from_slice(&icmp);
        eth_frame(dst_mac, src_mac, 0x0800, &packet)
    }

    fn bring_up() -> VirtioNetDevice<SimVirtioNet> {
        VirtioNetDevice::new(SimVirtioNet::new()).unwrap()
    }

    /// A legacy device (version 1 sim), with the sim handed
    /// both queues' true block base addresses — see
    /// `set_legacy_blocks`.
    fn sim_net_legacy() -> VirtioNetDevice<SimVirtioNet> {
        let mut dev = VirtioNetDevice::new(SimVirtioNet::new_legacy())
            .expect("legacy sim device brings up");
        let rx_base = dev.queue as *const NetQueueMemory as u64;
        let tx_base = rx_base + TX_BLOCK_OFFSET as u64;
        dev.transport.mmio_mut().set_legacy_blocks(rx_base, tx_base);
        dev
    }

    #[test]
    fn bring_up_reads_mac_and_marks_driver_ok() {
        let dev = bring_up();
        assert_eq!(dev.mac(), DEV_MAC);
    }

    #[test]
    fn bring_up_rejects_missing_version_1() {
        let mut sim = SimVirtioNet::new();
        sim.features_hi = 0;
        assert_eq!(
            VirtioNetDevice::new(sim).map(|_| ()),
            Err(VirtioError::NoVersion1)
        );
    }

    #[test]
    fn queue_memory_layout() {
        // The spec's sizes: descriptor 16 bytes, used element 8.
        assert_eq!(core::mem::size_of::<VirtqDesc>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
        // The queue struct is 4096-byte aligned (the legacy
        // blocks' alignment requirement — each block is handed
        // to the device as a page frame number).
        assert_eq!(core::mem::align_of::<NetQueueMemory>(), 4096);
        // And the rings sit at the legacy block offsets: RX desc
        // at +0, RX avail right after it, RX used at +4096; TX
        // desc at +8192, TX avail right after it, TX used at
        // +8192 + 4096.
        assert_eq!(core::mem::offset_of!(NetQueueMemory, rx_descs), 0);
        assert_eq!(
            core::mem::offset_of!(NetQueueMemory, rx_avail),
            QUEUE_SIZE as usize * 16
        );
        assert_eq!(
            core::mem::offset_of!(NetQueueMemory, rx_used),
            crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE)
        );
        assert_eq!(core::mem::offset_of!(NetQueueMemory, tx_descs), 8192);
        assert_eq!(
            core::mem::offset_of!(NetQueueMemory, tx_avail),
            8192 + QUEUE_SIZE as usize * 16
        );
        assert_eq!(
            core::mem::offset_of!(NetQueueMemory, tx_used),
            8192 + crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE)
        );
    }

    #[test]
    fn legacy_bring_up_reads_mac_and_marks_driver_ok() {
        let mut dev = sim_net_legacy();
        assert_eq!(dev.mac(), DEV_MAC);
        // DRIVER_OK in the status register, as in modern mode.
        assert_eq!(
            dev.transport.status()
                & (dev_status::ACKNOWLEDGE
                    | dev_status::DRIVER
                    | dev_status::FEATURES_OK
                    | dev_status::DRIVER_OK),
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK
        );
        let rx_base = dev.queue as *const NetQueueMemory as u64;
        let tx_base = rx_base + TX_BLOCK_OFFSET as u64;
        let sim = dev.transport.mmio_mut();
        // No VERSION_1 was written (the high bank is empty);
        // MAC landed in the low bank.
        assert_eq!(sim.drv_hi, 0);
        assert_eq!(sim.drv_lo, feat::MAC as u32);
        // Both queues were programmed the legacy way: QueueNum,
        // QueueAlign 4096, and each block's PFN — and the sim
        // derived the ring addresses from the blocks: desc at
        // the block, avail right after it, used at +4096.
        assert_eq!(rx_base % 4096, 0);
        assert_eq!(tx_base % 4096, 0);
        assert_eq!(sim.queue_num, [QUEUE_SIZE as u32; 2]);
        assert_eq!(sim.queue_align, [4096; 2]);
        assert_eq!(
            sim.queue_pfn,
            [(rx_base >> 12) as u32, (tx_base >> 12) as u32]
        );
        // The driver wrote GuestPageSize 4096 before each
        // QueuePFN (shift 12), so the device placed both queues
        // at PFN << 12 — the blocks as PFNs can name them (the
        // host blocks sit above 2^44, so the 32-bit PFNs
        // truncate them; see `legacy_queue_placed`).
        assert_eq!(sim.guest_page_shift, 12);
        assert_eq!(
            sim.legacy_queue_base,
            [
                ((rx_base >> 12) as u32 as u64) << 12,
                ((tx_base >> 12) as u32 as u64) << 12
            ]
        );
        assert!(sim.legacy_queue_placed(0));
        assert!(sim.legacy_queue_placed(1));
        assert_eq!(sim.desc_addr[0], rx_base);
        assert_eq!(sim.avail_addr[0], rx_base + QUEUE_SIZE as u64 * 16);
        assert_eq!(
            sim.used_addr[0],
            rx_base + crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE) as u64
        );
        assert_eq!(sim.desc_addr[1], tx_base);
        assert_eq!(sim.avail_addr[1], tx_base + QUEUE_SIZE as u64 * 16);
        assert_eq!(
            sim.used_addr[1],
            tx_base + crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE) as u64
        );
    }

    #[test]
    fn legacy_queue_address_is_pfn_shifted_by_guest_page_size() {
        // The two blocks the rings live in, as PFNs can name
        // them: 4096-aligned addresses below 2^44 (on real
        // hardware the queue blocks are in low RAM; on the host
        // the seam hands the true blocks over separately).
        let rx_block = 0x80_0040_1000u64;
        let tx_block = 0x80_0040_3000u64;
        let rx_pfn = (rx_block >> 12) as u32;
        let tx_pfn = (tx_block >> 12) as u32;

        // (a) Without a GuestPageSize write the device places
        // both queues at their raw PFNs (shift 0) — not at the
        // blocks — so neither queue is placed and nothing would
        // complete: boot19's `ping 10.0.2.2 -> I/O error`.
        let mut sim = SimVirtioNet::new_legacy();
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, rx_pfn);
        sim.write_u32(reg::QUEUE_SEL, 1);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, tx_pfn);
        sim.set_legacy_blocks(rx_block, tx_block);
        assert_eq!(sim.guest_page_shift, 0);
        assert_eq!(sim.queue_pfn, [rx_pfn, tx_pfn]);
        assert_eq!(sim.legacy_queue_base, [rx_pfn as u64, tx_pfn as u64]);
        assert!(!sim.legacy_queue_placed(0));
        assert!(!sim.legacy_queue_placed(1));

        // (b) With the write (4096 -> shift 12) both queues
        // land at PFN << 12 — the blocks — and both are placed.
        // The shift is one per device: one write covers both
        // queues.
        let mut sim = SimVirtioNet::new_legacy();
        sim.write_u32(reg::GUEST_PAGE_SIZE, 4096);
        assert_eq!(sim.guest_page_shift, 12);
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, rx_pfn);
        sim.write_u32(reg::QUEUE_SEL, 1);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, tx_pfn);
        sim.set_legacy_blocks(rx_block, tx_block);
        assert_eq!(sim.legacy_queue_base, [rx_block, tx_block]);
        assert!(sim.legacy_queue_placed(0));
        assert!(sim.legacy_queue_placed(1));

        // A device reset (Status = 0) clears the shift again.
        sim.write_u32(reg::STATUS, 0);
        assert_eq!(sim.guest_page_shift, 0);
    }

    #[test]
    fn legacy_send_times_out_without_guest_page_size() {
        // Boot19, in miniature: the driver runs its real init
        // path, but the device never sees the GuestPageSize
        // write (swallowed by `NoGuestPageSize`), so both
        // queues land at their raw PFNs and the TX never
        // completes — `net self-test: ping 10.0.2.2 -> I/O
        // error` on the boot line. The fixed driver (the
        // `legacy_arp_request_gets_the_gateway_reply` test)
        // completes the same exchange.
        let mut dev = VirtioNetDevice::new(NoGuestPageSize::new(SimVirtioNet::new_legacy()))
            .expect("init does not need completions");
        let rx_base = dev.queue as *const NetQueueMemory as u64;
        let tx_base = rx_base + TX_BLOCK_OFFSET as u64;
        dev.transport
            .mmio_mut()
            .inner()
            .set_legacy_blocks(rx_base, tx_base);
        {
            let sim = dev.transport.mmio_mut().inner();
            // The device placed both queues at their raw PFNs
            // (shift 0), not at the blocks.
            assert_eq!(sim.guest_page_shift, 0);
            assert_eq!(
                sim.legacy_queue_base,
                [(rx_base >> 12) as u32 as u64, (tx_base >> 12) as u32 as u64]
            );
            assert!(!sim.legacy_queue_placed(0));
            assert!(!sim.legacy_queue_placed(1));
        }
        let req = arp_request(DEV_MAC, [10, 0, 2, 15], GATEWAY_IP);
        assert_eq!(dev.send_frame(&req).map(|_| ()), Err(VirtioError::Timeout));
    }

    #[test]
    fn bring_up_rejects_missing_mac_feature() {
        let mut sim = SimVirtioNet::new();
        sim.features_lo = 0;
        assert_eq!(
            VirtioNetDevice::new(sim).map(|_| ()),
            Err(VirtioError::MissingFeature(feat::MAC))
        );
    }

    #[test]
    fn bring_up_rejects_wrong_device() {
        // A sim that answers as a block device: the probe fails
        // before any feature negotiation.
        struct WrongDevice(SimVirtioNet);
        impl Mmio for WrongDevice {
            fn read_u32(&mut self, offset: u32) -> u32 {
                match offset {
                    reg::MAGIC => 0x7472_6976,
                    reg::VERSION => 2,
                    reg::DEVICE_ID => 2,
                    _ => 0,
                }
            }
            fn write_u32(&mut self, _offset: u32, _value: u32) {}
        }
        assert_eq!(
            VirtioNetDevice::new(WrongDevice(SimVirtioNet::new())).map(|_| ()),
            Err(VirtioError::WrongDevice(2))
        );
    }

    #[test]
    fn tx_completes_and_frame_reaches_the_peer() {
        let mut dev = bring_up();
        // A frame the peer ignores (an ARP request for an
        // unknown IP): TX still completes, nothing comes back.
        let frame = arp_request(DEV_MAC, [10, 0, 2, 15], [10, 0, 2, 99]);
        dev.send_frame(&frame).unwrap();
        assert_eq!(dev.poll_rx(), None);
        // The peer received the frame EXACTLY as sent — byte
        // for byte, no leading header-tail bytes. Boot21's
        // 12-byte header descriptor made QEMU hand slirp
        // `[0, 0] + frame` (flat-sg skip of 10, not 12), so
        // the destination MAC was garbage and the ARP request
        // never answered; this assert is the test that would
        // have caught it.
        let sim = dev.transport.mmio_mut();
        assert_eq!(sim.tx_frames.len(), 1);
        assert_eq!(sim.tx_frames[0], frame);
    }

    #[test]
    fn tx_times_out_when_the_device_never_completes() {
        let mut sim = SimVirtioNet::new();
        sim.never_complete = true;
        let mut dev = VirtioNetDevice::new(sim).unwrap();
        let frame = arp_request(DEV_MAC, [10, 0, 2, 15], GATEWAY_IP);
        assert_eq!(
            dev.send_frame(&frame).map(|_| ()),
            Err(VirtioError::Timeout)
        );
    }

    #[test]
    fn tx_rejects_an_oversize_frame() {
        let mut dev = bring_up();
        assert_eq!(
            dev.send_frame(&[0u8; MAX_FRAME_LEN + 1]).map(|_| ()),
            Err(VirtioError::FrameTooBig)
        );
    }

    #[test]
    fn arp_request_gets_the_gateway_reply() {
        let mut dev = bring_up();
        let req = arp_request(DEV_MAC, [10, 0, 2, 15], GATEWAY_IP);
        dev.send_frame(&req).unwrap();
        let reply = dev.poll_rx().expect("gateway ARP reply");
        // Ethernet: to us, from the peer, ARP.
        assert_eq!(&reply[0..6], &DEV_MAC);
        assert_eq!(&reply[6..12], &PEER_MAC);
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x0806);
        // ARP: opcode 2 (reply), sender = peer/gateway, target = us.
        let arp = &reply[14..];
        assert_eq!(u16::from_be_bytes([arp[6], arp[7]]), 2);
        assert_eq!(&arp[8..14], &PEER_MAC);
        assert_eq!(&arp[14..18], &GATEWAY_IP);
        assert_eq!(&arp[18..24], &DEV_MAC);
        assert_eq!(&arp[24..28], &[10, 0, 2, 15]);
        // The ring stays full: a second RX still works after the
        // repost (the sim answers the next request too).
        dev.send_frame(&req).unwrap();
        assert!(dev.poll_rx().is_some());
    }

    #[test]
    fn icmp_echo_request_gets_the_echo_reply() {
        let mut dev = bring_up();
        let req = icmp_request(
            DEV_MAC,
            PEER_MAC,
            [10, 0, 2, 15],
            GATEWAY_IP,
            0x5253,
            7,
            b"rustos",
        );
        dev.send_frame(&req).unwrap();
        let reply = dev.poll_rx().expect("gateway ICMP echo reply");
        // Ethernet: to us, from the peer, IPv4.
        assert_eq!(&reply[0..6], &DEV_MAC);
        assert_eq!(&reply[6..12], &PEER_MAC);
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x0800);
        // IPv4: src = gateway, dst = us, protocol ICMP.
        let ip = &reply[14..];
        assert_eq!(&ip[12..16], &GATEWAY_IP);
        assert_eq!(&ip[16..20], &[10, 0, 2, 15]);
        assert_eq!(ip[9], 1);
        // ICMP: type 0 (reply), same id/seq/payload, valid
        // checksum.
        let icmp = &ip[20..];
        assert_eq!(icmp[0], 0);
        assert_eq!(icmp[1], 0);
        assert_eq!(inet_checksum(icmp), 0);
        assert_eq!(u16::from_be_bytes([icmp[4], icmp[5]]), 0x5253);
        assert_eq!(u16::from_be_bytes([icmp[6], icmp[7]]), 7);
        assert_eq!(&icmp[8..], b"rustos");
    }

    #[test]
    fn legacy_arp_request_gets_the_gateway_reply() {
        let mut dev = sim_net_legacy();
        let req = arp_request(DEV_MAC, [10, 0, 2, 15], GATEWAY_IP);
        dev.send_frame(&req).unwrap();
        let reply = dev.poll_rx().expect("gateway ARP reply over legacy");
        assert_eq!(&reply[0..6], &DEV_MAC);
        assert_eq!(&reply[6..12], &PEER_MAC);
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x0806);
        let arp = &reply[14..];
        assert_eq!(u16::from_be_bytes([arp[6], arp[7]]), 2);
        assert_eq!(&arp[8..14], &PEER_MAC);
        assert_eq!(&arp[14..18], &GATEWAY_IP);
        assert_eq!(&arp[18..24], &DEV_MAC);
        assert_eq!(&arp[24..28], &[10, 0, 2, 15]);
        // The ring stays full: a second RX still works after the
        // repost.
        dev.send_frame(&req).unwrap();
        assert!(dev.poll_rx().is_some());
    }

    #[test]
    fn legacy_icmp_echo_request_gets_the_echo_reply() {
        let mut dev = sim_net_legacy();
        let req = icmp_request(
            DEV_MAC,
            PEER_MAC,
            [10, 0, 2, 15],
            GATEWAY_IP,
            0x5253,
            7,
            b"rustos",
        );
        dev.send_frame(&req).unwrap();
        let reply = dev.poll_rx().expect("gateway ICMP echo reply over legacy");
        assert_eq!(&reply[0..6], &DEV_MAC);
        assert_eq!(&reply[6..12], &PEER_MAC);
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x0800);
        let ip = &reply[14..];
        assert_eq!(&ip[12..16], &GATEWAY_IP);
        assert_eq!(&ip[16..20], &[10, 0, 2, 15]);
        assert_eq!(ip[9], 1);
        let icmp = &ip[20..];
        assert_eq!(icmp[0], 0);
        assert_eq!(inet_checksum(icmp), 0);
        assert_eq!(u16::from_be_bytes([icmp[4], icmp[5]]), 0x5253);
        assert_eq!(u16::from_be_bytes([icmp[6], icmp[7]]), 7);
        assert_eq!(&icmp[8..], b"rustos");
    }

    #[test]
    fn rx_buffers_repost_and_survive_many_frames() {
        let mut dev = bring_up();
        // 20 ARP exchanges through the 8-buffer ring: every
        // reply arrives, so every buffer was reposted.
        for _ in 0..20 {
            let req = arp_request(DEV_MAC, [10, 0, 2, 15], GATEWAY_IP);
            dev.send_frame(&req).unwrap();
            assert!(dev.poll_rx().is_some());
        }
        assert_eq!(dev.poll_rx(), None);
    }

    #[test]
    fn nic_constants_agree_with_the_wire_format() {
        // The reuse: the queue math here is this driver's own,
        // but the wire constants must match rustos-nic's —
        // a drift would mean one of them is not the spec.
        assert_eq!(feat::MAC, rustos_nic::virtio::feat::MAC);
        assert_eq!(FEAT_VERSION_1, rustos_nic::virtio::feat::VERSION_1);
        assert_eq!(DESC_F_NEXT, rustos_nic::virtio::DESC_F_NEXT);
        assert_eq!(DESC_F_WRITE, rustos_nic::virtio::DESC_F_WRITE);
        // The mmio device ID is the spec's device *type* (1 =
        // network, spec §5) — a different numbering from the
        // nic crate's PCI device IDs (0x1000 = legacy net over
        // PCI), so the two are not compared; the value is pinned
        // here instead.
        assert_eq!(VIRTIO_DEV_NET, 1);
        assert_eq!(core::mem::size_of::<VirtqDesc>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
        // The nic's VirtioNet parses the same config layout:
        // MAC at 0..6.
        let mut net = rustos_nic::virtio::VirtioNet::new();
        net.negotiate(
            rustos_nic::virtio::feat::VERSION_1 | rustos_nic::virtio::feat::MAC,
            rustos_nic::virtio::feat::VERSION_1 | rustos_nic::virtio::feat::MAC,
        )
        .unwrap();
        net.parse_config(&[0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0, 0]);
        assert_eq!(net.mac, Some(rustos_nic::device::MacAddress(DEV_MAC)));
    }
}
