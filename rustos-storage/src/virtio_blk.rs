//! The virtio-blk driver (Phase 5 of the RISC-V port): one
//! virtio block device over the mmio transport, as a
//! [`BlockDevice`].
//!
//! The device is QEMU's `virtio-blk-device` on the `virt`
//! machine, at the first `virtio,mmio` DTB slot (0x10001000, IRQ
//! 1 — the kernel finds it; this driver only knows the slot base
//! it is handed). The protocol is the virtio 1.x block device
//! (spec §5.2): one virtqueue (queue 0), one outstanding request
//! at a time, polled — the same discipline as the x86 AHCI driver
//! (polling, no interrupts; the device's IRQ line is never
//! enabled in the PLIC).
//!
//! A request is a 3-descriptor chain (spec §5.2.6):
//!
//! ```text
//! desc[0]  header:  { type: u32, reserved: u32, sector: u64 }  (device reads)
//! desc[1]  data:    the caller's buffer                       (read: device writes,
//!                                                            write: device reads)
//! desc[2]  status:  one byte, 0 = ok                          (device writes)
//! ```
//!
//! Request types: `IN` (0, read), `OUT` (1, write), `FLUSH` (4,
//! flush — only when the device offers the `FLUSH` feature, see
//! below). The driver publishes the chain head on the available
//! ring, fences, writes `QueueNotify`, then polls the used ring's
//! index until it advances (bounded — a dead device is
//! [`VirtioError::Timeout`], not a hung boot), and checks the
//! status byte the device wrote.
//!
//! The queue memory (descriptor table + available ring + used
//! ring) is one leaked, 4096-byte-aligned heap allocation — the
//! device needs physical addresses that never move, and on RISC-V
//! the Sv39 identity map makes a RAM virtual address equal its
//! physical address, so the driver hands the device the buffer
//! addresses as-is. That identity assumption is the same one the
//! AHCI driver makes (via `phys_mem_offset` there); it is stated
//! here, not hidden: if RustOS ever maps RAM non-identically,
//! this driver needs a real DMA address translation. The data
//! buffers themselves are the caller's slices (the mount code's
//! heap image, the fs flush's image slices) — also identity
//! mapped, for the same reason. The layout is the legacy block
//! layout (descriptor table at +0, avail ring right after it,
//! used ring at `legacy_used_offset(QUEUE_SIZE)` = 4096): modern
//! mode addresses the three rings individually, legacy mode
//! hands the device the block's page frame number and the device
//! derives the same three addresses — one layout serves both.
//!
//! Feature negotiation: in modern mode the driver wants
//! `VERSION_1` (mandatory — without it the modern queue layout
//! does not apply) and `FLUSH` when offered. In legacy mode
//! there is no `VERSION_1` to want (a legacy device by
//! definition does not offer it), so the driver wants `FLUSH`
//! only. QEMU offers both. `flush()` issues a real `FLUSH`
//! request when negotiated, and is a no-op otherwise — the sector
//! writes themselves already reached the host file by the time
//! they complete; the flush is the belt-and-braces sync, the same
//! role as AHCI's `FLUSH CACHE EXT`. A `FLUSH` request carries no
//! data, so its chain is header + status only (two descriptors):
//! QEMU's `virtqueue_map_desc` (hw/virtio/virtio.c) rejects any
//! zero-length descriptor in a chain — "virtio: zero sized
//! buffers are not allowed" — and drops the whole request
//! without completing it, so a zero-length data descriptor in
//! the middle would make every flush time out (boot21:
//! `write -> -5` with the data already on disk, because the
//! sector write completed and only the flush never did).
//!
//! Why this queue is not `rustos-nic`'s `Virtqueue`: the nic
//! queue is a borrowed-slice helper for multi-chain net traffic
//! (its `completed_since` allocates a `Vec` per poll); the block
//! driver is single-flight polling over DMA memory it owns, and
//! the queue math for one chain at a time is ~60 lines. The
//! descriptor/ring layout is the spec's, not the nic's — the two
//! implementations agree on the wire format (both tested against
//! their own device), and the nic file is the reference for the
//! layout constants. A shared queue crate would be the third
//! implementation of the same 60 lines; this phase does not buy
//! it.

use alloc::boxed::Box;
use core::ptr::addr_of;

use crate::ahci::Mmio;
use crate::block::{BlockDevice, BlockError};
use crate::SECTOR_SIZE;
use crate::virtio_mmio::{
    legacy_used_offset, negotiate, status as dev_status, VirtioError,
    VirtioMmio, FEAT_VERSION_1, VIRTIO_DEV_BLK,
};

/// Virtio-blk feature bits (spec §5.2.3). Only `FLUSH` is
/// negotiated (plus the mandatory `VERSION_1`); the rest are
/// named here so a reader can see what was deliberately not
/// asked for.
pub mod feat {
    pub const SIZE_MAX: u64 = 1 << 1;
    pub const SEG_MAX: u64 = 1 << 2;
    pub const GEOMETRY: u64 = 1 << 4;
    pub const RO: u64 = 1 << 5;
    pub const BLK_SIZE: u64 = 1 << 6;
    /// The device accepts `FLUSH` requests (type 4).
    pub const FLUSH: u64 = 1 << 9;
    pub const TOPOLOGY: u64 = 1 << 10;
    pub const CONFIG_WCE: u64 = 1 << 11;
    pub const DISCARD: u64 = 1 << 13;
    pub const WRITE_ZEROES: u64 = 1 << 14;
}

/// Virtio-blk request types (spec §5.2.6).
pub mod req {
    pub const IN: u32 = 0;
    pub const OUT: u32 = 1;
    pub const FLUSH: u32 = 4;
}

/// Virtio-blk status bytes (spec §5.2.6): 0 is the only success.
pub mod req_status {
    pub const OK: u8 = 0;
    pub const IOERR: u8 = 1;
    pub const UNSUPP: u8 = 2;
}

/// Descriptor flags (spec §2.6.5): NEXT chains to `next`,
/// WRITE means the device writes the buffer.
pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;

/// Descriptors in the one queue. 16 is far more than the
/// single-flight driver uses (3 per request) and far less than
/// QEMU's 128 maximum — the queue memory stays small.
pub const QUEUE_SIZE: u16 = 16;
/// Largest single request, in sectors (64 KiB): bigger buffers
/// are split into several requests by `transfer`.
pub const MAX_SECTORS_PER_REQUEST: u64 = 128;
/// Poll bound for one request's completion: a device that has not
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

/// The available ring (spec §2.6.6): flags, index, one entry per
/// descriptor, and the used-event field the driver never sets.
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

/// The queue memory: descriptor table, request header, status
/// byte, and both rings, in one allocation. 4096-byte aligned,
/// laid out as a legacy queue block: descriptor table at +0,
/// avail ring right after it, used ring at
/// `legacy_used_offset(QUEUE_SIZE)` (4096), then the header and
/// status byte. Modern mode addresses the three rings
/// individually; legacy mode hands the device the block's page
/// frame number and the device derives the same three addresses
/// — one layout serves both. The header and status byte live
/// here (driver-owned, device-visible) so a request needs no
/// extra allocation: descriptor 0 points at `header`, descriptor
/// 2 at `status`, descriptor 1 at the caller's buffer.
#[repr(C, align(4096))]
pub struct QueueMemory {
    pub descs: [VirtqDesc; QUEUE_SIZE as usize],
    pub avail: AvailRing,
    _pad: [u8; LEGACY_PAD_LEN],
    pub used: UsedRing,
    pub header: [u8; 16],
    pub status: u8,
}

/// Padding between the avail ring and the used ring, so `used`
/// lands at `legacy_used_offset(QUEUE_SIZE)`: the descriptor
/// table ends at `QUEUE_SIZE * 16` and the avail ring follows
/// it immediately (both alignments divide those offsets), so the
/// pad is the gap up to the first 4096-byte boundary.
const LEGACY_PAD_LEN: usize = legacy_used_offset(QUEUE_SIZE)
    - (core::mem::size_of::<[VirtqDesc; QUEUE_SIZE as usize]>()
        + core::mem::size_of::<AvailRing>());

// The legacy layout is pinned at compile time: if a field
// changes size, the build fails here instead of the device
// reading the rings at the wrong addresses on a legacy boot.
const _: () = assert!(core::mem::align_of::<QueueMemory>() == 4096);
const _: () = assert!(
    core::mem::offset_of!(QueueMemory, used) == legacy_used_offset(QUEUE_SIZE)
);
const _: () = assert!(
    core::mem::offset_of!(QueueMemory, avail)
        == core::mem::size_of::<[VirtqDesc; QUEUE_SIZE as usize]>()
);

impl Default for QueueMemory {
    fn default() -> Self {
        Self {
            descs: [VirtqDesc::default(); QUEUE_SIZE as usize],
            avail: AvailRing {
                flags: 0,
                idx: 0,
                ring: [0u16; QUEUE_SIZE as usize],
                used_event: 0,
            },
            _pad: [0u8; LEGACY_PAD_LEN],
            used: UsedRing {
                flags: 0,
                idx: 0,
                ring: [UsedElem::default(); QUEUE_SIZE as usize],
                avail_event: 0,
            },
            header: [0u8; 16],
            status: 0,
        }
    }
}

/// Order prior descriptor/ring writes before the device sees the
/// new available index (spec §2.6: the driver must ensure the
/// descriptor table and available ring are visible to the device
/// before the notify). On RISC-V that is a `fence`; on the host
/// (where the "device" is the same thread's test code) it is a
/// no-op.
#[cfg(target_arch = "riscv64")]
fn memory_barrier() {
    unsafe {
        core::arch::asm!("fence");
    }
}

#[cfg(not(target_arch = "riscv64"))]
fn memory_barrier() {}

/// One virtio block device: the mmio transport plus its queue.
/// `M` is the register access (the kernel's volatile MMIO
/// pointer, or a simulated device in host tests).
pub struct VirtioBlkDisk<M: Mmio> {
    transport: VirtioMmio<M>,
    /// The queue memory, leaked at init (the device holds its
    /// physical address for the disk's lifetime).
    queue: &'static mut QueueMemory,
    /// Sectors the device reports (from config `capacity`).
    sectors: u64,
    /// Available-ring index the driver will publish next.
    avail_idx: u16,
    /// Used-ring index the driver has consumed up to.
    used_idx: u16,
    /// True when `FLUSH` was negotiated: `flush()` sends a real
    /// request then, and is a no-op otherwise.
    can_flush: bool,
}

impl<M: Mmio> VirtioBlkDisk<M> {
    /// Bring up the device at the slot `mmio` addresses: probe,
    /// the status dance, feature negotiation, queue 0 setup, and
    /// the capacity read. Returns the ready disk, or the first
    /// step that failed.
    pub fn new(mmio: M) -> Result<Self, VirtioError> {
        let mut transport = VirtioMmio::new(mmio);
        let probe = transport.probe(VIRTIO_DEV_BLK)?;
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
            feat::FLUSH
        } else {
            FEAT_VERSION_1 | feat::FLUSH
        };
        let (accepted, _) = negotiate(offered, wanted);
        transport.set_driver_features(accepted);
        transport.set_status(
            dev_status::ACKNOWLEDGE | dev_status::DRIVER | dev_status::FEATURES_OK,
        );
        if transport.status() & dev_status::FEATURES_OK == 0 {
            return Err(VirtioError::FeaturesRejected);
        }
        // Queue 0: the request queue. 16 descriptors is the
        // driver's size; the device must support at least that.
        transport.select_queue(0);
        let max = transport.queue_num_max();
        if (max as u16) < QUEUE_SIZE {
            return Err(VirtioError::QueueTooSmall);
        }
        let queue = Box::leak(Box::new(QueueMemory::default()));
        // The block base is the descriptor table's address (the
        // rings live in the one allocation — the device sees
        // physical addresses; VA == PA under the identity map —
        // see the module docs). Modern mode takes the three ring
        // addresses; legacy mode takes the block's page frame
        // number and derives the same three addresses.
        let desc_pa = queue as *const QueueMemory as u64;
        if legacy {
            transport.setup_queue_legacy(0, QUEUE_SIZE, desc_pa);
        } else {
            let avail_pa = addr_of!(queue.avail) as u64;
            let used_pa = addr_of!(queue.used) as u64;
            transport.setup_queue(0, QUEUE_SIZE, desc_pa, avail_pa, used_pa);
        }
        transport.set_status(
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK,
        );
        // Capacity: config + 0, u64 little-endian sectors.
        let mut cap = [0u8; 8];
        transport.read_config(0, &mut cap);
        let sectors = u64::from_le_bytes(cap);
        Ok(Self {
            transport,
            queue,
            sectors,
            avail_idx: 0,
            used_idx: 0,
            can_flush: accepted & feat::FLUSH != 0,
        })
    }

    /// Sectors the device reports.
    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    /// One request: `op` (`IN`/`OUT`/`FLUSH`) at `sector` over
    /// the data buffer at `buf` (`buf_len` bytes; null/0 for
    /// `FLUSH`). Builds the descriptor chain, publishes,
    /// notifies, and polls for completion.
    ///
    /// The chain is three descriptors for `IN`/`OUT` (header,
    /// data, status) and two for `FLUSH` (header, status — a
    /// flush carries no data, spec §5.2.6, and a zero-length
    /// data descriptor in the middle is rejected by QEMU, which
    /// drops the request without completing it; see the module
    /// docs). A zero-length data buffer for `IN`/`OUT` is
    /// refused outright, so no zero-length descriptor is ever
    /// presented on the queue.
    ///
    /// The buffer is a raw pointer because the device's access
    /// differs by direction — it *writes* the buffer on a read
    /// and only *reads* it on a write — and the caller's slice
    /// (`&mut [u8]` for reads, `&[u8]` for writes) must not be
    /// re-typed to match. The caller guarantees the buffer lives
    /// for the call and is a whole number of sectors of at most
    /// [`MAX_SECTORS_PER_REQUEST`] sectors.
    ///
    /// # Safety
    ///
    /// `buf` must point at `buf_len` readable (and, for `IN`,
    /// writable) bytes for the duration of the call.
    unsafe fn request(
        &mut self,
        op: u32,
        sector: u64,
        buf: *mut u8,
        buf_len: usize,
    ) -> Result<(), VirtioError> {
        // The header: type, reserved, sector (all little-endian).
        self.queue.header[0..4].copy_from_slice(&op.to_le_bytes());
        self.queue.header[4..8].copy_from_slice(&0u32.to_le_bytes());
        self.queue.header[8..16].copy_from_slice(&sector.to_le_bytes());
        self.queue.status = 0xFF; // the device overwrites it
        let header_pa = addr_of!(self.queue.header) as u64;
        let status_pa = addr_of!(self.queue.status) as u64;
        let buf_pa = buf as u64;
        let data_writable = op == req::IN;
        let is_flush = op == req::FLUSH;
        // A read or write with no data would present a
        // zero-length data descriptor, which QEMU rejects (see
        // the module docs) — refuse it instead of timing out.
        if !is_flush && buf_len == 0 {
            return Err(VirtioError::BadBuffer);
        }
        // Descriptor 0: header (device reads). Descriptor 1: data
        // (device writes on a read, reads on a write) — or the
        // status byte, for a flush, which carries no data.
        // Descriptor 2: status (device writes), reads/writes only.
        self.queue.descs[0] = VirtqDesc {
            addr: header_pa,
            len: 16,
            flags: DESC_F_NEXT,
            next: 1,
        };
        if is_flush {
            self.queue.descs[1] = VirtqDesc {
                addr: status_pa,
                len: 1,
                flags: DESC_F_WRITE,
                next: 0,
            };
        } else {
            self.queue.descs[1] = VirtqDesc {
                addr: buf_pa,
                len: buf_len as u32,
                flags: DESC_F_NEXT | if data_writable { DESC_F_WRITE } else { 0 },
                next: 2,
            };
            self.queue.descs[2] = VirtqDesc {
                addr: status_pa,
                len: 1,
                flags: DESC_F_WRITE,
                next: 0,
            };
        }
        // Publish the head (descriptor 0) on the available ring:
        // the ring slot first, then the index — the device reads
        // the index to learn a new entry exists.
        let slot = (self.avail_idx as usize) % (QUEUE_SIZE as usize);
        self.queue.avail.ring[slot] = 0;
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.queue.avail.idx = self.avail_idx;
        memory_barrier();
        self.transport.notify(0);
        // Poll the used index until it advances past what the
        // driver has consumed. The device writes it (volatile:
        // the read must not be cached or hoisted out of the loop).
        let mut iters = 0u32;
        loop {
            let used_idx = unsafe {
                core::ptr::read_volatile(addr_of!(self.queue.used.idx))
            };
            if used_idx != self.used_idx {
                break;
            }
            iters += 1;
            if iters >= POLL_ITERS {
                return Err(VirtioError::Timeout);
            }
        }
        // The completed entry: id must be the chain head (0), and
        // the device must have written the data (on a read) plus
        // the status byte — `len` is the bytes the device wrote
        // into the chain (spec §2.6.8).
        let elem = self.queue.used.ring[(self.used_idx as usize) % (QUEUE_SIZE as usize)];
        self.used_idx = self.used_idx.wrapping_add(1);
        if elem.id != 0 {
            return Err(VirtioError::DeviceStatus(req_status::IOERR));
        }
        let expect = if data_writable { buf_len as u32 + 1 } else { 1 };
        if elem.len != expect {
            return Err(VirtioError::DeviceStatus(req_status::IOERR));
        }
        if self.queue.status != req_status::OK {
            return Err(VirtioError::DeviceStatus(self.queue.status));
        }
        Ok(())
    }

    /// One transfer over whole sectors, split into
    /// [`MAX_SECTORS_PER_REQUEST`]-sector requests.
    fn transfer(
        &mut self,
        op: u32,
        mut sector: u64,
        buf: *mut u8,
        buf_len: usize,
    ) -> Result<(), BlockError> {
        if !buf_len.is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::BadBuffer);
        }
        let count = (buf_len / SECTOR_SIZE) as u64;
        if sector
            .checked_add(count)
            .is_none_or(|end| end > self.sectors)
        {
            return Err(BlockError::OutOfRange);
        }
        let mut done = 0usize;
        while done < buf_len {
            let take = (buf_len - done).min(MAX_SECTORS_PER_REQUEST as usize * SECTOR_SIZE);
            // SAFETY: `buf` points at `buf_len` bytes for the
            // call (the caller's contract — see `request`), and
            // `done + take <= buf_len`, so the chunk pointer is
            // in bounds; the device access is bounded by the
            // request itself.
            let chunk = unsafe { buf.add(done) };
            // SAFETY: as above — the chunk pointer is in bounds
            // for the request's duration.
            unsafe { self.request(op, sector, chunk, take) }.map_err(|e| match e {
                VirtioError::Timeout => BlockError::Timeout,
                VirtioError::DeviceStatus(_) => BlockError::DeviceError,
                VirtioError::OutOfRange => BlockError::OutOfRange,
                VirtioError::BadBuffer => BlockError::BadBuffer,
                _ => BlockError::DeviceError,
            })?;
            done += take;
            sector += (take / SECTOR_SIZE) as u64;
        }
        Ok(())
    }
}

impl<M: Mmio> BlockDevice for VirtioBlkDisk<M> {
    fn sector_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.transfer(req::IN, lba, buf.as_mut_ptr(), buf.len())
    }

    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        // The device only reads the buffer on a write, so lending
        // the shared slice's pointer is sound — `transfer` never
        // writes through it for `OUT` (the descriptor is not
        // `WRITE`-flagged, and the device honours the flag).
        self.transfer(req::OUT, lba, buf.as_ptr() as *mut u8, buf.len())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        if !self.can_flush {
            return Ok(());
        }
        // A FLUSH request has no data buffer: the chain is
        // header + status only (two descriptors — see
        // `request`), and the used length the device reports
        // is 1 (the status byte alone).
        // SAFETY: null pointer with length 0 — `request` never
        // dereferences it (a flush builds no data descriptor).
        unsafe { self.request(req::FLUSH, 0, core::ptr::null_mut(), 0) }
            .map_err(|_| BlockError::DeviceError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::reg;
    use crate::virtio_mmio::NoGuestPageSize;
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    /// A simulated virtio-blk device behind the `Mmio` trait:
    /// a register file plus a backing store, which processes
    /// queue notifications synchronously — the host-test stand-in
    /// for QEMU's `virtio-blk-device`. The driver writes
    /// registers; the sim answers like hardware: on `QueueNotify`
    /// it walks the available ring, performs each request against
    /// the backing store, writes the used ring, and bumps the used
    /// index. Guest-memory addresses are host pointers in the
    /// test (the driver hands the sim the same addresses it would
    /// hand QEMU), so the sim dereferences them directly.
    ///
    /// The register file models the banked feature registers
    /// properly (unlike the flat `MockMmio`): `DEVICE_FEATURES`
    /// returns the low bank under select 0 and the high bank under
    /// select 1, and `DRIVER_FEATURES` stores per bank.
    struct SimVirtioBlk {
        /// Feature banks the device offers.
        features_lo: u32,
        features_hi: u32,
        /// Which feature bank is selected (0 or 1).
        feat_sel: u32,
        /// Driver features written per bank.
        drv_lo: u32,
        drv_hi: u32,
        /// Device status byte.
        status: u8,
        /// Currently selected queue.
        queue_sel: u32,
        /// Queue number the driver requested.
        queue_num: u32,
        /// Transport version this sim reports (1 = legacy,
        /// 2 = modern). A legacy sim offers no `VERSION_1`
        /// feature bit, and its queue is programmed with
        /// QueueNum/QueueAlign/QueuePFN instead of the modern
        /// address registers.
        legacy: bool,
        /// Legacy queue alignment (from the QueueAlign write).
        queue_align: u32,
        /// Legacy queue block PFN (from the QueuePFN write).
        queue_pfn: u32,
        /// The guest page shift (QEMU's `guest_page_shift`):
        /// `ctz32` of the last `GuestPageSize` write, 0 until
        /// one happens — and reset to 0 by a device reset
        /// (`Status` = 0), as QEMU's `virtio_mmio_reset` does.
        /// QEMU places the queue at `PFN << guest_page_shift`
        /// on the QueuePFN write, so a driver that never writes
        /// `GuestPageSize` gets its queue at the raw PFN.
        guest_page_shift: u32,
        /// The queue address the device uses: the PFN shifted
        /// by `guest_page_shift`, computed on each QueuePFN
        /// write (see `legacy_queue_placed`). With the driver's
        /// `GuestPageSize` = 4096 write this is PFN << 12; without
        /// it, the raw PFN — unmapped low memory on real QEMU.
        legacy_queue_base: u64,
        /// True block base, handed to the sim by the test after
        /// init (see `set_legacy_block`): the host heap sits
        /// above 2^44, so the 32-bit PFN the driver wrote cannot
        /// name the block — QEMU knows the true address because
        /// it is the hypervisor; the test tells the sim the same
        /// way. 0 until set.
        legacy_block: u64,
        /// Queue addresses (64-bit, from the low/high registers).
        desc_addr: u64,
        avail_addr: u64,
        used_addr: u64,
        /// Backing store: the disk image, in 512-byte sectors.
        backing: Vec<u8>,
        /// Next available-ring entry the sim has not processed.
        next_avail: u16,
        /// When set, the next request completes with this status
        /// byte instead of OK (one-shot failure injection).
        fail_status: Option<u8>,
        /// Chains dropped for carrying a zero-length descriptor
        /// (QEMU's `virtqueue_map_desc` rejection — see
        /// `process_chain`): the device never sees such a
        /// request and never completes it. Tests assert this
        /// stays 0 for every chain the driver builds.
        zero_len_rejected: u32,
        /// When set, notifications do nothing: the driver times
        /// out (a dead device).
        never_complete: bool,
    }

    impl SimVirtioBlk {
        fn new(sectors: u64) -> Self {
            Self {
                features_lo: (feat::FLUSH as u32) | (feat::SIZE_MAX as u32),
                features_hi: 1, // VERSION_1, bit 32
                feat_sel: 0,
                drv_lo: 0,
                drv_hi: 0,
                status: 0,
                queue_sel: 0,
                queue_num: 0,
                legacy: false,
                queue_align: 0,
                queue_pfn: 0,
                guest_page_shift: 0,
                legacy_queue_base: 0,
                legacy_block: 0,
                desc_addr: 0,
                avail_addr: 0,
                used_addr: 0,
                backing: vec![0u8; sectors as usize * SECTOR_SIZE],
                next_avail: 0,
                fail_status: None,
                zero_len_rejected: 0,
                never_complete: false,
            }
        }

        /// A legacy sim: version 1, no `VERSION_1` feature bit.
        fn new_legacy(sectors: u64) -> Self {
            let mut sim = Self::new(sectors);
            sim.legacy = true;
            sim.features_hi = 0; // no VERSION_1 on a legacy device
            sim
        }

        fn with_backing(backing: Vec<u8>) -> Self {
            let mut sim = Self::new((backing.len() / SECTOR_SIZE) as u64);
            sim.backing = backing;
            sim
        }

        fn with_backing_legacy(backing: Vec<u8>) -> Self {
            let mut sim = Self::new_legacy((backing.len() / SECTOR_SIZE) as u64);
            sim.backing = backing;
            sim
        }

        /// Derive the queue's ring addresses from a legacy
        /// block base, the way QEMU does when the driver writes
        /// QueuePFN: descriptor table at the block, avail ring
        /// right after it, used ring at the first `queue_align`
        /// boundary after the avail ring (4096 as written by the
        /// driver; 4096 if the driver never wrote QueueAlign).
        fn derive_legacy_rings(&mut self, block: u64) {
            let num = self.queue_num as u64;
            let align = if self.queue_align == 0 {
                4096
            } else {
                self.queue_align as u64
            };
            let desc = block;
            let avail = desc + num * 16;
            let used = (avail + 4 + num * 2 + 2).div_ceil(align) * align;
            self.desc_addr = desc;
            self.avail_addr = avail;
            self.used_addr = used;
        }

        /// Test seam: hand the sim the queue block's true base
        /// address (see the `legacy_block` field) and derive the
        /// ring addresses from it. Called after
        /// `VirtioBlkDisk::new`, before any I/O.
        fn set_legacy_block(&mut self, base: u64) {
            self.legacy_block = base;
            self.derive_legacy_rings(base);
        }

        /// True when the queue address the device uses — the
        /// PFN shifted by `guest_page_shift` — is the block the
        /// driver wrote the rings into. QEMU computes the queue
        /// address on the QueuePFN write as `PFN <<
        /// guest_page_shift` and reads the avail ring there; the
        /// rings the driver wrote live at `legacy_block`. On the
        /// host the block sits above 2^44 so the 32-bit PFN
        /// truncates it, and the comparison is against the block
        /// as a PFN can name it (its low 32 PFN bits shifted
        /// back). With shift 0 — the driver never wrote
        /// `GuestPageSize` — the base is the raw PFN and the
        /// check fails: the device is looking at unmapped low
        /// memory, reads an empty avail ring there, and never
        /// completes anything (boot19: `Disk(Timeout)` on the
        /// first read).
        fn legacy_queue_placed(&self) -> bool {
            self.legacy_queue_base == ((self.legacy_block >> 12) as u32 as u64) << 12
        }

        fn capacity(&self) -> u64 {
            (self.backing.len() / SECTOR_SIZE) as u64
        }

        /// Read a u16 from guest memory (a host pointer in the
        /// test): the avail/used ring `idx` fields live at offset
        /// 2 and are only 2-byte aligned — a u32 read there would
        /// be misaligned.
        unsafe fn guest_u16(addr: u64) -> u16 {
            unsafe { core::ptr::read_volatile(addr as *const u16) }
        }

        /// Process every available entry the driver published
        /// since the last notification.
        fn process_queue(&mut self) {
            if self.never_complete {
                return;
            }
            // A legacy queue the device placed at the wrong
            // address (no GuestPageSize write — the device is
            // reading an empty avail ring at the raw PFN) never
            // completes anything: the driver times out, exactly
            // as on boot19. Modern queues are not gated — they
            // are programmed with full 64-bit addresses.
            if self.legacy && !self.legacy_queue_placed() {
                return;
            }
            if self.avail_addr == 0 || self.desc_addr == 0 || self.used_addr == 0 {
                return;
            }
            // Available index lives at avail + 2 (a u16).
            let avail_idx = unsafe { Self::guest_u16(self.avail_addr + 2) };
            while self.next_avail != avail_idx {
                let slot = (self.next_avail as usize) % (QUEUE_SIZE as usize);
                // Available ring entry: the head descriptor index.
                let head = unsafe {
                    core::ptr::read_volatile(
                        (self.avail_addr + 4 + (slot * 2) as u64) as *const u16,
                    )
                };
                self.process_chain(head);
                self.next_avail = self.next_avail.wrapping_add(1);
            }
        }

        /// Perform one descriptor chain against the backing
        /// store and complete it on the used ring. The chain is
        /// walked from `head` following NEXT: header first, the
        /// status byte last, data descriptors (if any) in the
        /// middle — a read/write carries one, a flush carries
        /// none (header + status only).
        ///
        /// QEMU's `virtqueue_map_desc` (hw/virtio/virtio.c)
        /// rejects any zero-length descriptor in a chain —
        /// "virtio: zero sized buffers are not allowed" — and
        /// `virtqueue_pop` returns NULL, so the device never
        /// sees the request and never completes it: the driver
        /// polls until its bound and times out. The sim drops
        /// such a chain the same way (no used entry, counted in
        /// `zero_len_rejected`) instead of completing it.
        fn process_chain(&mut self, head: u16) {
            let read_desc = |i: u16| -> (u64, u32, u16, u16) {
                let at = self.desc_addr + (i as u64) * 16;
                let addr = unsafe { core::ptr::read_volatile(at as *const u64) };
                let len = unsafe { core::ptr::read_volatile((at + 8) as *const u32) };
                let flags = unsafe { core::ptr::read_volatile((at + 12) as *const u16) };
                let next = unsafe { core::ptr::read_volatile((at + 14) as *const u16) };
                (addr, len, flags, next)
            };
            // Walk the chain (descriptor indices, not offsets
            // from the head — the driver always uses head 0, but
            // the walk is correct for any head).
            let mut chain: Vec<(u64, u32, u16, u16)> = Vec::new();
            let mut idx = head;
            loop {
                let d = read_desc(idx);
                chain.push(d);
                if d.2 & DESC_F_NEXT == 0 {
                    break;
                }
                idx = d.3;
                if chain.len() > QUEUE_SIZE as usize {
                    return; // descriptor loop: drop it, never complete
                }
            }
            if chain.iter().any(|d| d.1 == 0) {
                self.zero_len_rejected += 1;
                return;
            }
            let (hdr_addr, _, _, _) = chain[0];
            let (status_addr, _, _, _) = *chain.last().unwrap();
            // Header: type, reserved, sector.
            let rtype = unsafe { core::ptr::read_volatile(hdr_addr as *const u32) };
            let sector = unsafe { core::ptr::read_volatile((hdr_addr + 8) as *const u64) };
            let mut written: u32 = 1; // the status byte
            let mut status = req_status::OK;
            if let Some(fail) = self.fail_status.take() {
                status = fail;
            } else {
                match rtype {
                    req::IN => {
                        if chain.len() != 3 {
                            status = req_status::UNSUPP;
                        } else {
                            let (data_addr, data_len, _, _) = chain[1];
                            let start = sector as usize * SECTOR_SIZE;
                            let end = start + data_len as usize;
                            if end > self.backing.len() {
                                status = req_status::IOERR;
                            } else {
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        self.backing.as_ptr().add(start),
                                        data_addr as *mut u8,
                                        data_len as usize,
                                    );
                                }
                                written = data_len + 1;
                            }
                        }
                    }
                    req::OUT => {
                        if chain.len() != 3 {
                            status = req_status::UNSUPP;
                        } else {
                            let (data_addr, data_len, _, _) = chain[1];
                            let start = sector as usize * SECTOR_SIZE;
                            let end = start + data_len as usize;
                            if end > self.backing.len() {
                                status = req_status::IOERR;
                            } else {
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        data_addr as *const u8,
                                        self.backing.as_mut_ptr().add(start),
                                        data_len as usize,
                                    );
                                }
                            }
                        }
                    }
                    req::FLUSH => {
                        if chain.len() != 2 {
                            status = req_status::UNSUPP;
                        }
                        // Nothing to move: the flush is the
                        // completion itself (used length 1, the
                        // status byte alone).
                    }
                    _ => status = req_status::UNSUPP,
                }
            }
            // Status byte, then the used entry, then the used idx.
            unsafe {
                core::ptr::write_volatile(status_addr as *mut u8, status);
            }
            let used_idx = unsafe { Self::guest_u16(self.used_addr + 2) };
            let used_slot = (used_idx as usize) % (QUEUE_SIZE as usize);
            let elem_at = self.used_addr + 4 + (used_slot * 8) as u64;
            unsafe {
                core::ptr::write_volatile(elem_at as *mut u32, head as u32);
                core::ptr::write_volatile((elem_at + 4) as *mut u32, written);
                core::ptr::write_volatile((self.used_addr + 2) as *mut u16, used_idx + 1);
            }
        }
    }

    // Config + 4: the high dword of the capacity.
    const CONFIG_HI: u32 = reg::CONFIG + 4;

    impl Mmio for SimVirtioBlk {
        fn read_u32(&mut self, offset: u32) -> u32 {
            match offset {
                reg::MAGIC => crate::virtio_mmio::VIRTIO_MMIO_MAGIC,
                reg::VERSION => {
                    if self.legacy {
                        1
                    } else {
                        2
                    }
                }
                reg::DEVICE_ID => VIRTIO_DEV_BLK,
                reg::VENDOR_ID => 0x1AF4,
                reg::DEVICE_FEATURES => {
                    if self.feat_sel == 0 {
                        self.features_lo
                    } else {
                        self.features_hi
                    }
                }
                reg::QUEUE_NUM_MAX => 128,
                reg::STATUS => self.status as u32,
                reg::QUEUE_NUM => self.queue_num,
                reg::INTERRUPT_STATUS => 0,
                reg::CONFIG => self.capacity() as u32,
                CONFIG_HI => (self.capacity() >> 32) as u32,
                _ => 0,
            }
        }

        fn write_u32(&mut self, offset: u32, value: u32) {
            match offset {
                reg::DEVICE_FEATURES_SEL => self.feat_sel = value,
                reg::DRIVER_FEATURES_SEL => self.feat_sel = value,
                reg::DRIVER_FEATURES => {
                    if self.feat_sel == 0 {
                        self.drv_lo = value;
                    } else {
                        self.drv_hi = value;
                    }
                }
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
                reg::QUEUE_SEL => self.queue_sel = value,
                reg::QUEUE_NUM => self.queue_num = value,
                reg::QUEUE_ALIGN => self.queue_align = value,
                reg::GUEST_PAGE_SIZE => {
                    // QEMU's `ctz32(value)`: 4096 -> shift 12.
                    self.guest_page_shift = value.trailing_zeros();
                }
                reg::QUEUE_PFN => {
                    self.queue_pfn = value;
                    // The queue address QEMU places the rings
                    // at: PFN << guest_page_shift. With the
                    // driver's GuestPageSize write this is
                    // PFN << 12; without it, the raw PFN (see
                    // `legacy_queue_placed`).
                    self.legacy_queue_base = (value as u64) << self.guest_page_shift;
                    // The PFN alone cannot name the block on the
                    // host (the heap sits above 2^44 — see
                    // `legacy_block`): the ring addresses are
                    // derived when the test hands over the true
                    // base via `set_legacy_block`. If it already
                    // did, derive now.
                    if self.legacy_block != 0 {
                        let block = self.legacy_block;
                        self.derive_legacy_rings(block);
                    }
                }
                reg::QUEUE_DESC_LOW => {
                    self.desc_addr = (self.desc_addr & 0xFFFF_FFFF_0000_0000) | value as u64
                }
                reg::QUEUE_DESC_HIGH => {
                    self.desc_addr =
                        (self.desc_addr & 0xFFFF_FFFF) | ((value as u64) << 32)
                }
                reg::QUEUE_DRIVER_LOW => {
                    self.avail_addr = (self.avail_addr & 0xFFFF_FFFF_0000_0000) | value as u64
                }
                reg::QUEUE_DRIVER_HIGH => {
                    self.avail_addr =
                        (self.avail_addr & 0xFFFF_FFFF) | ((value as u64) << 32)
                }
                reg::QUEUE_DEVICE_LOW => {
                    self.used_addr = (self.used_addr & 0xFFFF_FFFF_0000_0000) | value as u64
                }
                reg::QUEUE_DEVICE_HIGH => {
                    self.used_addr =
                        (self.used_addr & 0xFFFF_FFFF) | ((value as u64) << 32)
                }
                reg::QUEUE_NOTIFY => self.process_queue(),
                reg::INTERRUPT_ACK => {}
                _ => {}
            }
        }
    }

    fn sim_disk(sectors: u64) -> VirtioBlkDisk<SimVirtioBlk> {
        VirtioBlkDisk::new(SimVirtioBlk::new(sectors)).expect("sim device brings up")
    }

    #[test]
    fn init_negotiates_version_1_and_flush() {
        let mut disk = sim_disk(16384);
        assert_eq!(disk.sector_count(), 16384);
        assert_eq!(disk.sector_size(), 512);
        assert!(disk.can_flush);
        // The driver wrote DRIVER_OK into the status register.
        assert_eq!(
            disk.transport.status()
                & (dev_status::ACKNOWLEDGE
                    | dev_status::DRIVER
                    | dev_status::FEATURES_OK
                    | dev_status::DRIVER_OK),
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK
        );
        // And the negotiated features landed in the right banks:
        // VERSION_1 in the high bank, FLUSH in the low bank.
        let sim = disk.transport.mmio_mut();
        assert_eq!(sim.drv_hi, 1);
        assert_eq!(sim.drv_lo, 1 << 9);
    }

    #[test]
    fn read_write_roundtrip_over_the_sim() {
        let mut disk = sim_disk(16384);
        let mut w = [0u8; 4096];
        for (i, b) in w.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        disk.write_sectors(100, &w).unwrap();
        let mut r = [0u8; 4096];
        disk.read_sectors(100, &mut r).unwrap();
        assert_eq!(r, w);
        // Untouched sectors are zero.
        let mut z = [0xFFu8; 512];
        disk.read_sectors(0, &mut z).unwrap();
        assert!(z.iter().all(|b| *b == 0));
    }

    #[test]
    fn flush_issues_a_flush_request() {
        let mut disk = sim_disk(16);
        // A flush with no writes is a real request (the sim would
        // time out if the driver never notified — it returns Ok
        // only when the used ring advances).
        assert!(disk.flush().is_ok());
        // And the chain carried no zero-length descriptor (see
        // `flush_presents_no_zero_length_descriptor`).
        assert_eq!(disk.transport.mmio_mut().zero_len_rejected, 0);
    }

    #[test]
    fn flush_presents_no_zero_length_descriptor() {
        // Boot21: the flush's zero-length data descriptor made
        // QEMU drop the request without completing it, so the
        // driver timed out and the write returned -5 with the
        // data already on disk. The sim models QEMU's rejection
        // (see `process_chain`): a flush must complete with no
        // chain dropped — in both modes.
        let mut disk = sim_disk(16);
        assert!(disk.flush().is_ok());
        assert_eq!(disk.transport.mmio_mut().zero_len_rejected, 0);
        let mut disk = sim_disk_legacy(16);
        assert!(disk.flush().is_ok());
        assert_eq!(disk.transport.mmio_mut().zero_len_rejected, 0);
        // A write followed by a flush completes the same way:
        // the data lands and the flush lands, so the write
        // syscall's `-EIO` on boot21 cannot recur.
        let mut disk = sim_disk_legacy(16);
        disk.write_sectors(0, &[0xABu8; 512]).unwrap();
        assert!(disk.flush().is_ok());
        assert_eq!(disk.transport.mmio_mut().zero_len_rejected, 0);
    }

    #[test]
    fn sim_never_completes_a_chain_with_a_zero_length_descriptor() {
        // QEMU's rule, in miniature: a chain carrying a
        // zero-length descriptor is dropped at `virtqueue_pop`
        // and never completed — no used entry, no status byte.
        // The pre-fix flush built exactly such a chain (header,
        // zero-length data, status), so this is the test that
        // would have caught boot21's `write -> -5`.
        let queue = Box::leak(Box::new(QueueMemory::default()));
        let base = queue as *const QueueMemory as u64;
        let mut sim = SimVirtioBlk::new(16);
        // Modern queue programming: the three ring addresses.
        sim.write_u32(reg::QUEUE_DESC_LOW, base as u32);
        sim.write_u32(reg::QUEUE_DESC_HIGH, (base >> 32) as u32);
        let avail = base + QUEUE_SIZE as u64 * 16;
        sim.write_u32(reg::QUEUE_DRIVER_LOW, avail as u32);
        sim.write_u32(reg::QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
        let used = base + crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE) as u64;
        sim.write_u32(reg::QUEUE_DEVICE_LOW, used as u32);
        sim.write_u32(reg::QUEUE_DEVICE_HIGH, (used >> 32) as u32);
        // The chain: header (16, NEXT), zero-length data
        // (NEXT), status (1, WRITE) — the pre-fix FLUSH shape.
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&req::FLUSH.to_le_bytes());
        let status = 0xFFu8;
        let data = [0u8; 512];
        queue.descs[0] = VirtqDesc {
            addr: header.as_ptr() as u64,
            len: 16,
            flags: DESC_F_NEXT,
            next: 1,
        };
        queue.descs[1] = VirtqDesc {
            addr: data.as_ptr() as u64,
            len: 0,
            flags: DESC_F_NEXT,
            next: 2,
        };
        queue.descs[2] = VirtqDesc {
            addr: &status as *const u8 as u64,
            len: 1,
            flags: DESC_F_WRITE,
            next: 0,
        };
        queue.avail.ring[0] = 0;
        queue.avail.idx = 1;
        sim.write_u32(reg::QUEUE_NOTIFY, 0);
        assert_eq!(sim.zero_len_rejected, 1);
        assert_eq!(queue.used.idx, 0, "no completion for a dropped chain");
        assert_eq!(status, 0xFF, "the status byte was never written");
    }

    #[test]
    fn out_of_range_and_bad_buffer() {
        let mut disk = sim_disk(4);
        let mut buf = [0u8; 512];
        assert_eq!(disk.read_sectors(4, &mut buf), Err(BlockError::OutOfRange));
        assert_eq!(disk.read_sectors(3, &mut buf), Ok(()));
        let mut buf2 = [0u8; 1024];
        assert_eq!(disk.read_sectors(3, &mut buf2), Err(BlockError::OutOfRange));
        assert_eq!(disk.write_sectors(0, &[0u8; 100]), Err(BlockError::BadBuffer));
        assert_eq!(disk.read_sectors(0, &mut [0u8; 100]), Err(BlockError::BadBuffer));
    }

    #[test]
    fn device_ioerr_surfaces_as_device_error() {
        let mut disk = sim_disk(16);
        // The sim fails the next request with IOERR.
        disk.transport.mmio_mut().fail_status = Some(req_status::IOERR);
        let mut buf = [0u8; 512];
        assert_eq!(disk.read_sectors(0, &mut buf), Err(BlockError::DeviceError));
    }

    #[test]
    fn dead_device_times_out() {
        let mut sim = SimVirtioBlk::new(16);
        sim.never_complete = true;
        let mut disk = VirtioBlkDisk::new(sim).expect("init does not need completions");
        let mut buf = [0u8; 512];
        assert_eq!(disk.read_sectors(0, &mut buf), Err(BlockError::Timeout));
    }

    #[test]
    fn wrong_device_and_no_version_1_fail_init() {
        // A net device in the slot: probe rejects it (flat mock —
        // the sim always reports device 2).
        let mut regs = crate::ahci::MockMmio::new(0x100 / 4 + 2);
        regs.write_u32(reg::MAGIC, crate::virtio_mmio::VIRTIO_MMIO_MAGIC);
        regs.write_u32(reg::VERSION, 2);
        regs.write_u32(reg::DEVICE_ID, 1); // network
        let mut t = VirtioMmio::new(regs);
        assert_eq!(
            t.probe(VIRTIO_DEV_BLK),
            Err(VirtioError::WrongDevice(1))
        );
        // No VERSION_1 offered: init fails.
        let mut sim2 = SimVirtioBlk::new(16);
        sim2.features_hi = 0;
        match VirtioBlkDisk::new(sim2) {
            Err(VirtioError::NoVersion1) => {}
            other => panic!("expected NoVersion1, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn queue_memory_layout() {
        // The spec's sizes: descriptor 16 bytes, used element 8.
        assert_eq!(core::mem::size_of::<VirtqDesc>(), 16);
        assert_eq!(core::mem::size_of::<UsedElem>(), 8);
        // The queue struct is 4096-byte aligned (the legacy
        // block's alignment requirement — the block is handed to
        // the device as a page frame number).
        assert_eq!(core::mem::align_of::<QueueMemory>(), 4096);
        // And the rings sit at the legacy block offsets: desc at
        // +0, avail right after it, used at the first 4096-byte
        // boundary after the avail ring.
        assert_eq!(core::mem::offset_of!(QueueMemory, descs), 0);
        assert_eq!(
            core::mem::offset_of!(QueueMemory, avail),
            QUEUE_SIZE as usize * 16
        );
        assert_eq!(
            core::mem::offset_of!(QueueMemory, used),
            crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE)
        );
    }

    /// A legacy disk (version 1 sim), with the sim handed the
    /// queue block's true base address — see `set_legacy_block`.
    fn sim_disk_legacy(sectors: u64) -> VirtioBlkDisk<SimVirtioBlk> {
        let mut disk = VirtioBlkDisk::new(SimVirtioBlk::new_legacy(sectors))
            .expect("legacy sim device brings up");
        let block = disk.queue as *const QueueMemory as u64;
        disk.transport.mmio_mut().set_legacy_block(block);
        disk
    }

    #[test]
    fn legacy_init_negotiates_flush_without_version_1() {
        let mut disk = sim_disk_legacy(16384);
        assert_eq!(disk.sector_count(), 16384);
        assert_eq!(disk.sector_size(), 512);
        assert!(disk.can_flush);
        // DRIVER_OK in the status register, as in modern mode.
        assert_eq!(
            disk.transport.status()
                & (dev_status::ACKNOWLEDGE
                    | dev_status::DRIVER
                    | dev_status::FEATURES_OK
                    | dev_status::DRIVER_OK),
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK
        );
        let sim = disk.transport.mmio_mut();
        // No VERSION_1 was written (the high bank is empty);
        // FLUSH landed in the low bank.
        assert_eq!(sim.drv_hi, 0);
        assert_eq!(sim.drv_lo, 1 << 9);
        // The queue was programmed the legacy way: QueueNum,
        // QueueAlign 4096, and the block's PFN — and the sim
        // derived the ring addresses from the block: desc at
        // the block, avail right after it, used at +4096.
        let block = disk.queue as *const QueueMemory as u64;
        assert_eq!(block % 4096, 0);
        assert_eq!(sim.queue_num, QUEUE_SIZE as u32);
        assert_eq!(sim.queue_align, 4096);
        assert_eq!(sim.queue_pfn, (block >> 12) as u32);
        // The driver wrote GuestPageSize 4096 before QueuePFN
        // (shift 12), so the device placed the queue at
        // PFN << 12 — the block as a PFN can name it (the host
        // block sits above 2^44, so the 32-bit PFN truncates
        // it; the comparison is against the truncated
        // reconstruction, which is what `legacy_queue_placed`
        // checks).
        assert_eq!(sim.guest_page_shift, 12);
        assert_eq!(
            sim.legacy_queue_base,
            ((block >> 12) as u32 as u64) << 12
        );
        assert!(sim.legacy_queue_placed());
        assert_eq!(sim.desc_addr, block);
        assert_eq!(sim.avail_addr, block + QUEUE_SIZE as u64 * 16);
        assert_eq!(
            sim.used_addr,
            block + crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE) as u64
        );
    }

    #[test]
    fn legacy_read_write_roundtrip_over_the_sim() {
        let mut disk = sim_disk_legacy(16384);
        let mut w = [0u8; 4096];
        for (i, b) in w.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        disk.write_sectors(100, &w).unwrap();
        let mut r = [0u8; 4096];
        disk.read_sectors(100, &mut r).unwrap();
        assert_eq!(r, w);
        assert!(disk.flush().is_ok());
    }

    #[test]
    fn legacy_queue_address_is_pfn_shifted_by_guest_page_size() {
        // The block the rings live in, as a PFN can name it:
        // a 4096-aligned address below 2^44 (on real hardware
        // the queue block is in low RAM; on the host the seam
        // hands the true block over separately).
        let block = 0x80_0040_1000u64;
        let pfn = (block >> 12) as u32;

        // (a) Without a GuestPageSize write the device places
        // the queue at the raw PFN (shift 0) — not at the block
        // — so the queue is not placed and nothing would
        // complete: boot19's `Disk(Timeout)` on the first read.
        let mut sim = SimVirtioBlk::new_legacy(16);
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, pfn);
        sim.set_legacy_block(block);
        assert_eq!(sim.guest_page_shift, 0);
        assert_eq!(sim.queue_pfn, pfn);
        assert_eq!(sim.legacy_queue_base, pfn as u64);
        assert!(!sim.legacy_queue_placed());

        // (b) With the write (4096 -> shift 12) the queue
        // lands at PFN << 12 — the block — and the queue is
        // placed.
        let mut sim = SimVirtioBlk::new_legacy(16);
        sim.write_u32(reg::GUEST_PAGE_SIZE, 4096);
        assert_eq!(sim.guest_page_shift, 12);
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, pfn);
        sim.set_legacy_block(block);
        assert_eq!(sim.legacy_queue_base, block);
        assert!(sim.legacy_queue_placed());

        // A device reset (Status = 0) clears the shift again:
        // a re-init that forgot the write would place the queue
        // wrong again — which is why the write lives in
        // `setup_queue_legacy`, after every reset.
        sim.write_u32(reg::STATUS, 0);
        assert_eq!(sim.guest_page_shift, 0);
    }

    #[test]
    fn legacy_read_times_out_without_guest_page_size() {
        // Boot19, in miniature: the driver runs its real init
        // path, but the device never sees the GuestPageSize
        // write (swallowed by `NoGuestPageSize`), so the queue
        // lands at the raw PFN and the first read times out —
        // `fs: no disk mounted (Disk(Timeout))` on the boot
        // line. The fixed driver (the
        // `legacy_read_write_roundtrip_over_the_sim` test)
        // completes the same read.
        let mut disk = VirtioBlkDisk::new(NoGuestPageSize::new(SimVirtioBlk::new_legacy(
            16384,
        )))
        .expect("init does not need completions");
        let block = disk.queue as *const QueueMemory as u64;
        disk.transport.mmio_mut().inner().set_legacy_block(block);
        {
            let sim = disk.transport.mmio_mut().inner();
            // The device placed the queue at the raw PFN
            // (shift 0), not at the block: the rings the driver
            // wrote are not where the device is looking.
            assert_eq!(sim.guest_page_shift, 0);
            assert_eq!(sim.legacy_queue_base, (block >> 12) as u32 as u64);
            assert!(!sim.legacy_queue_placed());
        }
        let mut buf = [0u8; 512];
        assert_eq!(disk.read_sectors(0, &mut buf), Err(BlockError::Timeout));
    }

    #[test]
    fn legacy_read_sees_preseeded_backing() {
        let mut backing = vec![0u8; 4 * SECTOR_SIZE];
        backing[2 * SECTOR_SIZE..2 * SECTOR_SIZE + 5].copy_from_slice(b"hello");
        let mut disk = VirtioBlkDisk::new(SimVirtioBlk::with_backing_legacy(backing))
            .expect("legacy sim brings up");
        let block = disk.queue as *const QueueMemory as u64;
        disk.transport.mmio_mut().set_legacy_block(block);
        let mut buf = [0u8; 512];
        disk.read_sectors(2, &mut buf).unwrap();
        assert_eq!(&buf[..5], b"hello");
    }

    #[test]
    fn read_sees_preseeded_backing() {
        // The disk already has content before the driver touches
        // it, and a write survives a fresh driver over the same
        // backing store — the reboot persistence proof, in
        // miniature.
        let mut backing = vec![0u8; 4 * SECTOR_SIZE];
        backing[2 * SECTOR_SIZE..2 * SECTOR_SIZE + 5].copy_from_slice(b"hello");
        let mut disk =
            VirtioBlkDisk::new(SimVirtioBlk::with_backing(backing)).expect("sim brings up");
        let mut buf = [0u8; 512];
        disk.read_sectors(2, &mut buf).unwrap();
        assert_eq!(&buf[..5], b"hello");
        let mut w = [0u8; 512];
        w[..5].copy_from_slice(b"note!");
        disk.write_sectors(3, &w).unwrap();
        // The sim's backing store now holds the write; a second
        // driver over a copy of it sees the write (a "reboot").
        let backing = disk.transport.mmio_mut().backing.clone();
        let mut disk2 =
            VirtioBlkDisk::new(SimVirtioBlk::with_backing(backing)).expect("sim brings up");
        let mut buf2 = [0u8; 512];
        disk2.read_sectors(3, &mut buf2).unwrap();
        assert_eq!(&buf2[..5], b"note!");
        disk2.read_sectors(2, &mut buf2).unwrap();
        assert_eq!(&buf2[..5], b"hello");
    }

    #[test]
    fn multi_request_splitting() {
        // A 128 KiB transfer splits into 64 KiB requests (the
        // 128-sector cap) — the sim completes each one, and the
        // bytes land in order.
        let mut disk = sim_disk(1024);
        let mut w = vec![0u8; 128 * 1024];
        for (i, b) in w.iter_mut().enumerate() {
            *b = (i % 253) as u8;
        }
        disk.write_sectors(0, &w).unwrap();
        let mut r = vec![0u8; 128 * 1024];
        disk.read_sectors(0, &mut r).unwrap();
        assert_eq!(r, w);
    }
}
