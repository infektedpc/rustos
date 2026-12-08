//! The virtio-gpu driver (Phase 6 of the RISC-V port): a 2D
//! framebuffer on QEMU `virt` — the first after-parity item, and
//! the display the report (§6, §10) deferred until the serial
//! console had carried Phases 1–5.
//!
//! The device is QEMU's `virtio-gpu-device` on the `virt`
//! machine (device ID 16, found by scanning the DTB's
//! `virtio,mmio` slots — the kernel probes each slot; this driver
//! only knows the slot base it is handed). The protocol is the
//! virtio 1.x GPU device (spec §5.7), 2D mode only: no 3D/virgl,
//! no cursor queue, no EDID, no capsets.
//!
//! A command is a 2-descriptor chain on queue 0 (the control
//! queue — queue 1, the cursor queue, is never set up; the
//! minimal-driver precedent is queue 0 only, and if QEMU ever
//! refuses a control-only setup that is the first thing to
//! revisit):
//!
//! ```text
//! desc[0]  request:  24-byte header + command body  (device reads)
//! desc[1]  response: 24-byte header (+ body)        (device writes)
//! ```
//!
//! Every request and response starts with the fixed header
//! (`virtio_gpu_ctrl_hdr`, 24 bytes, all little-endian):
//!
//! ```text
//! type: u32, flags: u32, fence_id: u64, ctx_id: u32, padding: u32
//! ```
//!
//! The bring-up sequence (the spec's §5.7.4, in order):
//!
//! ```text
//! GET_DISPLAY_INFO  -> scanout 0's geometry (or the 1024x768
//!                        fallback when it reports disabled/zero)
//! RESOURCE_CREATE_2D (id 1, B8G8R8X8, width x height)
//! RESOURCE_ATTACH_BACKING (the guest framebuffer, one entry)
//! SET_SCANOUT (scanout 0 <- resource 1, at 0,0)
//! TRANSFER_TO_HOST_2D + RESOURCE_FLUSH (show the black screen)
//! ```
//!
//! A later paint is the same last step over the changed rect
//! ([`VirtioGpu::flush`]): render into the guest framebuffer,
//! transfer it to the host resource, flush it to the display.
//! The guest framebuffer is a leaked heap `Vec<u32>` — the device
//! needs a physical address that never moves, and on RISC-V the
//! Sv39 identity map makes a RAM virtual address equal its
//! physical address (the same identity assumption as the blk
//! driver; see `virtio_blk.rs`). The format is B8G8R8X8
//! (format 2): low byte blue, then green, then red, fourth byte
//! unused — exactly `rustos-fb`'s `PixelFormat::Bgr`, so the
//! kernel's framebuffer console draws into this buffer directly.
//!
//! Feature negotiation: the driver wants `VERSION_1` only. It
//! deliberately does *not* ask for `VIRGL` (bit 0, 3D mode) or
//! `EDID` (bit 1) — this is a 2D console, and asking for
//! features the driver cannot use would be a lie on the wire.
//!
//! Polling discipline, like the blk driver: the device's IRQ line
//! is never enabled in the PLIC; every command polls the used
//! ring's index (bounded — a dead device is
//! [`VirtioError::Timeout`], not a hung boot).
//!
//! The framebuffer size is capped ([`MAX_FB_BYTES`], 4 MiB): the
//! riscv heap is 16 MiB and already holds the 8 MiB disk-partition
//! cache (Phase 5), so a 1920x1080 display (8.3 MiB) does not fit
//! yet. 1024x768 (3 MiB) and 1280x800 (3.9 MiB) do. A bigger
//! display is a clean `DisplayTooBig` error — serial-only boot,
//! not a wedged one — until the heap grows or the partition cache
//! shrinks.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::addr_of;

use crate::ahci::Mmio;
use crate::virtio_blk::{AvailRing, UsedElem, UsedRing, VirtqDesc};
use crate::virtio_mmio::{
    legacy_used_offset, negotiate, status as dev_status, VirtioError,
    VirtioMmio, FEAT_VERSION_1, VIRTIO_DEV_GPU,
};

/// Virtio-gpu command types (spec §5.7.5, 2D only).
pub mod cmd {
    /// Ask the device for the scanout geometry.
    pub const GET_DISPLAY_INFO: u32 = 0x0100;
    /// Create a 2D host resource.
    pub const RESOURCE_CREATE_2D: u32 = 0x0101;
    /// Detach a resource from its scanout / destroy it.
    pub const RESOURCE_UNREF: u32 = 0x0102;
    /// Link a resource to a scanout.
    pub const SET_SCANOUT: u32 = 0x0103;
    /// Flush a resource's rect to the display.
    pub const RESOURCE_FLUSH: u32 = 0x0104;
    /// Copy a rect of the guest framebuffer into the host resource.
    pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
    /// Attach guest memory as a resource's backing store.
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
    /// Detach a resource's backing store.
    pub const RESOURCE_DETACH_BACKING: u32 = 0x0107;
}

/// Virtio-gpu response types (spec §5.7.5).
pub mod resp {
    /// Success, no body beyond the header.
    pub const OK_NODATA: u32 = 0x1100;
    /// Success, display-info body follows.
    pub const OK_DISPLAY_INFO: u32 = 0x1101;
    /// The device could not do what was asked.
    pub const ERR_UNSPEC: u32 = 0x1200;
    /// Out of host memory.
    pub const ERR_OUT_OF_MEMORY: u32 = 0x1201;
    /// Bad scanout id.
    pub const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
    /// Bad resource id.
    pub const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
    /// Bad context id.
    pub const ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
    /// Bad parameter (e.g. a rect outside the resource).
    pub const ERR_INVALID_PARAMETER: u32 = 0x1205;
}

/// Virtio-gpu pixel formats (spec §5.7.5). Only the BGR 32-bit
/// format is used: it is `rustos-fb`'s `Bgr` (low byte blue),
/// and the fourth byte is unused on both sides.
pub mod fmt {
    /// B8G8R8A8 — not used (the alpha byte buys nothing here).
    pub const B8G8R8A8: u32 = 1;
    /// B8G8R8X8 — the framebuffer format. Fourth byte unused.
    pub const B8G8R8X8: u32 = 2;
}

/// Descriptor flags (spec §2.6.5): NEXT chains to `next`,
/// WRITE means the device writes the buffer. (Same values as
/// the blk driver's — the spec's, not the blk driver's — so
/// they are restated here rather than imported.)
pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;

/// Descriptors in the one queue. 16 is far more than the
/// single-flight driver uses (2 per command) and far less than
/// QEMU's maximum — the queue memory stays small.
pub const QUEUE_SIZE: u16 = 16;
/// Poll bound for one command's completion: a device that has not
/// completed in this many used-index reads is declared dead.
pub const POLL_ITERS: u32 = 10_000_000;
/// The one host resource this driver creates (id 1).
pub const RESOURCE_ID: u32 = 1;
/// The one scanout (head) this driver drives (id 0).
pub const SCANOUT_ID: u32 = 0;
/// The spec's fallback when no display info is available (or all
/// displays are disabled): 1024x768 at display 0.
pub const FALLBACK_WIDTH: u32 = 1024;
pub const FALLBACK_HEIGHT: u32 = 768;
/// Largest framebuffer the driver will allocate, in bytes (4 MiB
/// — see the module docs: the 16 MiB heap already holds the 8 MiB
/// disk-partition cache).
pub const MAX_FB_BYTES: usize = 4 * 1024 * 1024;
/// How many scanouts a display-info response carries.
pub const MAX_SCANOUTS: usize = 16;

/// The fixed command/response header (spec §5.7.5): 24 bytes.
pub const HDR_LEN: usize = 24;
/// A display-info response: header + 16 scanout entries of 6
/// dwords each (x, y, width, height, enabled, flags). 24 + 16 *
/// 24 = 408 bytes — QEMU 8.2.2's `struct
/// virtio_gpu_resp_display_info` has no `num_scanouts`/`flags`
/// fields (those came in a later spec revision), so entry 0
/// follows the header directly at offset 24 and the device
/// reports 408 used bytes, not 416 (boot21:
/// `Init(ShortResponse(408))` — the driver asked for 416).
pub const DISPLAY_INFO_LEN: usize = 408;
/// One scanout entry's size in the display-info response.
pub const SCANOUT_ENTRY_LEN: usize = 24;
/// Request/response scratch: the largest command (attach-backing,
/// 48 bytes) and the largest response (display info, 408 bytes)
/// both fit in 512.
pub const SCRATCH_LEN: usize = 512;

// The scratch must hold the whole display-info response —
// checked at compile time, not in a test (a test-time assert on
// constants is what clippy flags).
const _: () = assert!(SCRATCH_LEN >= DISPLAY_INFO_LEN);

/// Why the virtio-gpu driver could not come up, or a command
/// failed. Every variant is a boot-line message on the kernel
/// side, not a panic: no display is a degraded (serial-only)
/// boot, not a dead one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuError {
    /// The transport / bring-up / queue step failed (probe,
    /// feature negotiation, queue setup, command timeout).
    Transport(VirtioError),
    /// The device answered a command with a response type the
    /// driver did not ask for — usually an `ERR_*` (the type is
    /// attached: `0x1200`–`0x1205`).
    Response(u32),
    /// The device completed a command but reported fewer used
    /// bytes than the response needs (the length is attached).
    ShortResponse(u32),
    /// The display the device reports needs more than
    /// [`MAX_FB_BYTES`] of framebuffer (width/height attached).
    DisplayTooBig { width: u32, height: u32 },
    /// The framebuffer allocation failed (heap full).
    OutOfMemory,
}

impl From<VirtioError> for GpuError {
    fn from(e: VirtioError) -> Self {
        GpuError::Transport(e)
    }
}

/// The queue memory: descriptor table, both rings, and the
/// request/response scratch, in one allocation. 4096-byte
/// aligned, laid out as a legacy queue block: descriptor table
/// at +0, avail ring right after it, used ring at
/// `legacy_used_offset(QUEUE_SIZE)` (4096), then the scratch.
/// Modern mode addresses the three rings individually; legacy
/// mode hands the device the block's page frame number and the
/// device derives the same three addresses — one layout serves
/// both. Nothing may sit between the descriptor table and the
/// avail ring, or a legacy device would read the rings at the
/// wrong addresses.
#[repr(C, align(4096))]
pub struct GpuQueueMemory {
    pub descs: [VirtqDesc; QUEUE_SIZE as usize],
    pub avail: AvailRing,
    _pad: [u8; LEGACY_PAD_LEN],
    pub used: UsedRing,
    pub req: [u8; SCRATCH_LEN],
    pub resp: [u8; SCRATCH_LEN],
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
const _: () = assert!(core::mem::align_of::<GpuQueueMemory>() == 4096);
const _: () = assert!(
    core::mem::offset_of!(GpuQueueMemory, used) == legacy_used_offset(QUEUE_SIZE)
);
const _: () = assert!(
    core::mem::offset_of!(GpuQueueMemory, avail)
        == core::mem::size_of::<[VirtqDesc; QUEUE_SIZE as usize]>()
);

impl Default for GpuQueueMemory {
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
            req: [0u8; SCRATCH_LEN],
            resp: [0u8; SCRATCH_LEN],
        }
    }
}

/// Order prior descriptor/ring writes before the device sees the
/// new available index (spec §2.6). On RISC-V that is a `fence`;
/// on the host (where the "device" is the same thread's test
/// code) it is a no-op. (Same shape as the blk driver's — the
/// two drivers do not share a helper; each owns its fence.)
#[cfg(target_arch = "riscv64")]
fn memory_barrier() {
    unsafe {
        core::arch::asm!("fence");
    }
}

#[cfg(not(target_arch = "riscv64"))]
fn memory_barrier() {}

/// One virtio GPU device: the mmio transport, its queue, and its
/// guest framebuffer. `M` is the register access (the kernel's
/// volatile MMIO pointer, or a simulated device in host tests).
pub struct VirtioGpu<M: Mmio> {
    transport: VirtioMmio<M>,
    /// The queue memory, leaked at init (the device holds its
    /// physical address for the device's lifetime).
    queue: &'static mut GpuQueueMemory,
    /// The guest framebuffer, leaked at init: `width * height`
    /// `u32` pixels in B8G8R8X8 order. The device reads it on
    /// every transfer; the kernel's framebuffer console draws
    /// into it directly.
    fb: &'static mut [u32],
    /// Display width in pixels (from GET_DISPLAY_INFO, or the
    /// 1024x768 fallback).
    width: u32,
    /// Display height in pixels.
    height: u32,
    /// Available-ring index the driver will publish next.
    avail_idx: u16,
    /// Used-ring index the driver has consumed up to.
    used_idx: u16,
}

// The queue and framebuffer are leaked `&'static mut` behind a
// single-hart, polling-only driver: the kernel touches this
// device with interrupts off on the syscall path and under its
// console discipline elsewhere, never from two CPUs at once
// (there is only one hart). Marking it `Send` lets the kernel
// hold it in a static, the same way `rustos-fb`'s `Framebuffer`
// is `Send`.
unsafe impl<M: Mmio + Send> Send for VirtioGpu<M> {}

impl<M: Mmio> VirtioGpu<M> {
    /// Bring up the device at the slot `mmio` addresses: probe,
    /// the status dance, feature negotiation, queue 0 setup, the
    /// display-info query, resource creation, backing attach, and
    /// scanout attach — ending with a flushed black screen.
    /// Returns the ready GPU, or the first step that failed.
    pub fn new(mmio: M) -> Result<Self, GpuError> {
        let mut transport = VirtioMmio::new(mmio);
        let probe = transport.probe(VIRTIO_DEV_GPU)?;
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
            return Err(GpuError::Transport(VirtioError::NoVersion1));
        }
        // VERSION_1 only in modern mode (no VIRGL (3D), no EDID
        // either way — a 2D console asks for nothing it cannot
        // use); nothing in legacy mode.
        let wanted = if legacy { 0 } else { FEAT_VERSION_1 };
        let (accepted, _) = negotiate(offered, wanted);
        transport.set_driver_features(accepted);
        transport.set_status(
            dev_status::ACKNOWLEDGE | dev_status::DRIVER | dev_status::FEATURES_OK,
        );
        if transport.status() & dev_status::FEATURES_OK == 0 {
            return Err(GpuError::Transport(VirtioError::FeaturesRejected));
        }
        // Queue 0: the control queue. 16 descriptors is the
        // driver's size; the device must support at least that.
        transport.select_queue(0);
        let max = transport.queue_num_max();
        if (max as u16) < QUEUE_SIZE {
            return Err(GpuError::Transport(VirtioError::QueueTooSmall));
        }
        let queue = Box::leak(Box::new(GpuQueueMemory::default()));
        // The block base is the descriptor table's address (the
        // rings live in the one allocation — the device sees
        // physical addresses; VA == PA under the identity map —
        // see the module docs). Modern mode takes the three ring
        // addresses; legacy mode takes the block's page frame
        // number and derives the same three addresses.
        let desc_pa = queue as *const GpuQueueMemory as u64;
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
        let mut gpu = Self {
            transport,
            queue,
            fb: &mut [],
            width: 0,
            height: 0,
            avail_idx: 0,
            used_idx: 0,
        };
        // Display geometry first: the framebuffer size depends on
        // it. A disabled/zero scanout 0 falls back to 1024x768
        // (the spec's suggested fallback).
        let (width, height) = gpu.display_size()?;
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .ok_or(GpuError::DisplayTooBig { width, height })?;
        if pixels
            .checked_mul(4)
            .is_none_or(|bytes| bytes > MAX_FB_BYTES)
        {
            return Err(GpuError::DisplayTooBig { width, height });
        }
        // The guest framebuffer: `try_reserve_exact` first, so an
        // oversized display is `OutOfMemory`, not an allocator
        // abort (`vec!` aborts on alloc failure).
        let mut fb_vec: Vec<u32> = Vec::new();
        fb_vec
            .try_reserve_exact(pixels)
            .map_err(|_| GpuError::OutOfMemory)?;
        fb_vec.resize(pixels, 0);
        gpu.fb = Box::leak(fb_vec.into_boxed_slice());
        gpu.width = width;
        gpu.height = height;
        gpu.create_2d()?;
        gpu.attach_backing()?;
        gpu.set_scanout()?;
        // Show the black screen now: a display that stays black
        // until the first print would look dead at boot.
        gpu.flush_full()?;
        Ok(gpu)
    }

    /// Display width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Display height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The guest framebuffer as raw pixels (B8G8R8X8). The
    /// kernel's framebuffer console draws into this slice; call
    /// [`flush`](Self::flush) afterwards to show it.
    pub fn framebuffer(&mut self) -> &mut [u32] {
        self.fb
    }

    /// The guest framebuffer's address (its physical address
    /// under the identity map — what the kernel hands to
    /// `rustos-fb`'s `Framebuffer::new`).
    pub fn framebuffer_ptr(&self) -> *mut u32 {
        self.fb.as_ptr() as *mut u32
    }

    /// The guest framebuffer's length in pixels.
    pub fn framebuffer_len(&self) -> usize {
        self.fb.len()
    }

    /// One command on the control queue: `req` (already written
    /// into the request scratch) is descriptor 0 (device reads),
    /// the response scratch is descriptor 1 (device writes).
    /// Publishes, notifies, polls the used ring (bounded), and
    /// checks the response header is `expect` with exactly
    /// `expect_len` used bytes. The response body stays in the
    /// scratch for the caller to read — callers that need the
    /// body ([`display_size`](Self::display_size)) read it before
    /// the next command overwrites it.
    fn command(&mut self, req_len: usize, expect: u32, expect_len: usize) -> Result<(), GpuError> {
        let req_pa = addr_of!(self.queue.req) as u64;
        let resp_pa = addr_of!(self.queue.resp) as u64;
        self.queue.descs[0] = VirtqDesc {
            addr: req_pa,
            len: req_len as u32,
            flags: DESC_F_NEXT,
            next: 1,
        };
        self.queue.descs[1] = VirtqDesc {
            addr: resp_pa,
            len: SCRATCH_LEN as u32,
            flags: DESC_F_WRITE,
            next: 0,
        };
        let slot = (self.avail_idx as usize) % (QUEUE_SIZE as usize);
        self.queue.avail.ring[slot] = 0;
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.queue.avail.idx = self.avail_idx;
        memory_barrier();
        self.transport.notify(0);
        // Poll the used index until it advances past what the
        // driver has consumed (volatile: the read must not be
        // cached or hoisted out of the loop).
        let mut iters = 0u32;
        loop {
            let used_idx =
                unsafe { core::ptr::read_volatile(addr_of!(self.queue.used.idx)) };
            if used_idx != self.used_idx {
                break;
            }
            iters += 1;
            if iters >= POLL_ITERS {
                return Err(GpuError::Transport(VirtioError::Timeout));
            }
        }
        let elem = self.queue.used.ring[(self.used_idx as usize) % (QUEUE_SIZE as usize)];
        self.used_idx = self.used_idx.wrapping_add(1);
        if elem.id != 0 {
            return Err(GpuError::Response(resp::ERR_UNSPEC));
        }
        // The type first: an error response is only a 24-byte
        // header (no body), so a length check before the type
        // check would misreport every device error as
        // `ShortResponse`. The length check below only applies
        // to a success-typed response.
        let rtype = u32::from_le_bytes(
            self.queue.resp[0..4]
                .try_into()
                .expect("resp scratch holds a 4-byte type"),
        );
        if rtype != expect {
            return Err(GpuError::Response(rtype));
        }
        if (elem.len as usize) < expect_len {
            return Err(GpuError::ShortResponse(elem.len));
        }
        Ok(())
    }

    /// Write the 24-byte command header into the request
    /// scratch: `type`, flags 0, fence 0, ctx 0, padding 0.
    fn header(&mut self, cmd: u32) {
        self.queue.req[0..4].copy_from_slice(&cmd.to_le_bytes());
        self.queue.req[4..8].copy_from_slice(&0u32.to_le_bytes());
        self.queue.req[8..16].copy_from_slice(&0u64.to_le_bytes());
        self.queue.req[16..20].copy_from_slice(&0u32.to_le_bytes());
        self.queue.req[20..24].copy_from_slice(&0u32.to_le_bytes());
    }

    /// Write one rect (x, y, width, height) at `at` in the
    /// request scratch. Every rect-bearing command lays its rect
    /// out this way.
    fn rect(&mut self, at: usize, x: u32, y: u32, width: u32, height: u32) {
        self.queue.req[at..at + 4].copy_from_slice(&x.to_le_bytes());
        self.queue.req[at + 4..at + 8].copy_from_slice(&y.to_le_bytes());
        self.queue.req[at + 8..at + 12].copy_from_slice(&width.to_le_bytes());
        self.queue.req[at + 12..at + 16].copy_from_slice(&height.to_le_bytes());
    }

    /// GET_DISPLAY_INFO: the scanout 0 geometry the device
    /// reports — `(width, height)`, falling back to 1024x768
    /// when scanout 0 is disabled or reports zero size. The
    /// display-info response is 408 bytes: header, then 16
    /// scanout entries of 24 bytes; entry 0 starts at offset
    /// 24 (x, y, width, height, enabled, flags).
    fn display_size(&mut self) -> Result<(u32, u32), GpuError> {
        self.header(cmd::GET_DISPLAY_INFO);
        self.command(HDR_LEN, resp::OK_DISPLAY_INFO, DISPLAY_INFO_LEN)?;
        let base = HDR_LEN;
        let w = u32::from_le_bytes(
            self.queue.resp[base + 8..base + 12]
                .try_into()
                .expect("display-info entry holds width"),
        );
        let h = u32::from_le_bytes(
            self.queue.resp[base + 12..base + 16]
                .try_into()
                .expect("display-info entry holds height"),
        );
        let enabled = u32::from_le_bytes(
            self.queue.resp[base + 16..base + 20]
                .try_into()
                .expect("display-info entry holds enabled"),
        );
        if enabled != 0 && w > 0 && h > 0 {
            Ok((w, h))
        } else {
            Ok((FALLBACK_WIDTH, FALLBACK_HEIGHT))
        }
    }

    /// RESOURCE_CREATE_2D: host resource 1, B8G8R8X8, the
    /// display size. Body after the header: resource_id,
    /// format, width, height (40 bytes total).
    fn create_2d(&mut self) -> Result<(), GpuError> {
        self.header(cmd::RESOURCE_CREATE_2D);
        self.queue.req[24..28].copy_from_slice(&RESOURCE_ID.to_le_bytes());
        self.queue.req[28..32].copy_from_slice(&fmt::B8G8R8X8.to_le_bytes());
        self.queue.req[32..36].copy_from_slice(&self.width.to_le_bytes());
        self.queue.req[36..40].copy_from_slice(&self.height.to_le_bytes());
        self.command(40, resp::OK_NODATA, HDR_LEN)
    }

    /// RESOURCE_ATTACH_BACKING: the guest framebuffer as the
    /// resource's one backing entry. Body after the header:
    /// resource_id, nr_entries (1), then one entry (addr u64,
    /// length u32, padding u32) — 48 bytes total.
    fn attach_backing(&mut self) -> Result<(), GpuError> {
        let addr = self.fb.as_ptr() as u64;
        let len = (self.fb.len() * 4) as u32;
        self.header(cmd::RESOURCE_ATTACH_BACKING);
        self.queue.req[24..28].copy_from_slice(&RESOURCE_ID.to_le_bytes());
        self.queue.req[28..32].copy_from_slice(&1u32.to_le_bytes());
        self.queue.req[32..40].copy_from_slice(&addr.to_le_bytes());
        self.queue.req[40..44].copy_from_slice(&len.to_le_bytes());
        self.queue.req[44..48].copy_from_slice(&0u32.to_le_bytes());
        self.command(48, resp::OK_NODATA, HDR_LEN)
    }

    /// SET_SCANOUT: scanout 0 <- resource 1, at (0, 0), the full
    /// display size. Body after the header: the rect, then
    /// scanout_id, resource_id (48 bytes total).
    fn set_scanout(&mut self) -> Result<(), GpuError> {
        self.header(cmd::SET_SCANOUT);
        self.rect(24, 0, 0, self.width, self.height);
        self.queue.req[40..44].copy_from_slice(&SCANOUT_ID.to_le_bytes());
        self.queue.req[44..48].copy_from_slice(&RESOURCE_ID.to_le_bytes());
        self.command(48, resp::OK_NODATA, HDR_LEN)
    }

    /// TRANSFER_TO_HOST_2D: copy `rect` of the guest framebuffer
    /// into the host resource. Body after the header: the rect,
    /// offset u64 (0), resource_id, padding (56 bytes total).
    fn transfer(&mut self, x: u32, y: u32, w: u32, h: u32) -> Result<(), GpuError> {
        self.header(cmd::TRANSFER_TO_HOST_2D);
        self.rect(24, x, y, w, h);
        self.queue.req[40..48].copy_from_slice(&0u64.to_le_bytes());
        self.queue.req[48..52].copy_from_slice(&RESOURCE_ID.to_le_bytes());
        self.queue.req[52..56].copy_from_slice(&0u32.to_le_bytes());
        self.command(56, resp::OK_NODATA, HDR_LEN)
    }

    /// RESOURCE_FLUSH: flush `rect` of the host resource to the
    /// display. Body after the header: the rect, resource_id,
    /// padding (48 bytes total).
    fn flush_rect_cmd(&mut self, x: u32, y: u32, w: u32, h: u32) -> Result<(), GpuError> {
        self.header(cmd::RESOURCE_FLUSH);
        self.rect(24, x, y, w, h);
        self.queue.req[40..44].copy_from_slice(&RESOURCE_ID.to_le_bytes());
        self.queue.req[44..48].copy_from_slice(&0u32.to_le_bytes());
        self.command(48, resp::OK_NODATA, HDR_LEN)
    }

    /// Paint `rect` to the display: transfer it to the host
    /// resource, then flush it. The rect is clamped to the
    /// display (a rect outside it is the device's
    /// `ERR_INVALID_PARAMETER`, not a guest fault).
    pub fn flush(&mut self, x: u32, y: u32, w: u32, h: u32) -> Result<(), GpuError> {
        let x = x.min(self.width);
        let y = y.min(self.height);
        let w = w.min(self.width.saturating_sub(x));
        let h = h.min(self.height.saturating_sub(y));
        if w == 0 || h == 0 {
            return Ok(());
        }
        self.transfer(x, y, w, h)?;
        self.flush_rect_cmd(x, y, w, h)
    }

    /// Paint the whole display (what the console mirror calls
    /// after every write batch).
    pub fn flush_full(&mut self) -> Result<(), GpuError> {
        self.flush(0, 0, self.width, self.height)
    }

    /// The register block, for tests (a host-test seam: the
    /// simulated-device tests below inspect the negotiated
    /// features and the commands the driver sent through it).
    #[cfg(test)]
    pub fn mmio_mut(&mut self) -> &mut M {
        self.transport.mmio_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::reg;
    use crate::virtio_mmio::NoGuestPageSize;
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    /// A simulated virtio-gpu device behind the `Mmio` trait:
    /// a register file plus command handling, which processes
    /// queue notifications synchronously — the host-test
    /// stand-in for QEMU's `virtio-gpu-device`. The driver
    /// writes registers; the sim answers like hardware: on
    /// `QueueNotify` it walks the available ring, performs each
    /// command against its recorded state, writes the response
    /// into the response buffer, and bumps the used ring.
    /// Guest-memory addresses are host pointers in the test (the
    /// driver hands the sim the same addresses it would hand
    /// QEMU), so the sim dereferences them directly.
    ///
    /// The register file models the banked feature registers
    /// properly (unlike the flat `MockMmio`): `DEVICE_FEATURES`
    /// returns the low bank under select 0 and the high bank
    /// under select 1, and `DRIVER_FEATURES` stores per bank.
    struct SimVirtioGpu {
        /// Feature banks the device offers (VERSION_1 in the
        /// high bank; nothing in the low bank).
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
        /// True block base, handed to the sim by the test
        /// (see `set_legacy_block`): the host heap sits above
        /// 2^44, so the 32-bit PFN the driver wrote cannot name
        /// the block — QEMU knows the true address because it is
        /// the hypervisor; the test tells the sim the same way.
        /// 0 until set.
        legacy_block: u64,
        /// Queue addresses (64-bit, from the low/high registers).
        desc_addr: u64,
        avail_addr: u64,
        used_addr: u64,
        /// Next available-ring entry the sim has not processed.
        next_avail: u16,
        /// What GET_DISPLAY_INFO reports for scanout 0.
        scanout_enabled: bool,
        scanout_w: u32,
        scanout_h: u32,
        /// The resource the driver created (id, format, w, h).
        created: Option<(u32, u32, u32, u32)>,
        /// The backing the driver attached (addr, length bytes).
        backing: Option<(u64, u32)>,
        /// The scanout the driver set (scanout_id, resource_id,
        /// width, height).
        scanout: Option<(u32, u32, u32, u32)>,
        /// Rects the driver transferred (TRANSFER_TO_HOST_2D).
        transfers: Vec<(u32, u32, u32, u32)>,
        /// RESOURCE_FLUSH commands seen.
        flushes: u32,
        /// The last request's bytes (copied out of guest memory
        /// on every command — the command-encoding proof).
        last_req: Vec<u8>,
        /// When set, the next command completes with this
        /// response type instead of its success type (one-shot
        /// failure injection).
        fail_next: Option<u32>,
        /// When set, notifications do nothing: the driver times
        /// out (a dead device).
        never_complete: bool,
    }

    // The device-side display-info size, independent of the
    // driver's `DISPLAY_INFO_LEN` so the tests keep catching
    // a mismatch: QEMU 8.2.2 sends
    // `sizeof(virtio_gpu_resp_display_info)` = 408 bytes
    // (header + 16 entries, no num_scanouts/flags words).
    const QEMU_DISPLAY_INFO_LEN: usize = 408;

    impl SimVirtioGpu {
        fn new() -> Self {
            Self {
                features_lo: 0,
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
                next_avail: 0,
                scanout_enabled: true,
                scanout_w: 1024,
                scanout_h: 768,
                created: None,
                backing: None,
                scanout: None,
                transfers: Vec::new(),
                flushes: 0,
                last_req: Vec::new(),
                fail_next: None,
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
        /// ring addresses from it. Unlike the blk driver's seam,
        /// this must be called BEFORE the first command is
        /// issued, not after init: `VirtioGpu::new` issues its
        /// first command (GET_DISPLAY_INFO) during init, so the
        /// sim needs the rings before then — which is why
        /// `sim_gpu_legacy` owns the queue allocation and hands
        /// the block over up front, instead of calling `new()`.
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
        /// completes anything (boot19: `Transport(Timeout)` on
        /// the display-size query).
        fn legacy_queue_placed(&self) -> bool {
            self.legacy_queue_base == ((self.legacy_block >> 12) as u32 as u64) << 12
        }

        /// Read a u16 from guest memory (a host pointer in the
        /// test): the avail/used ring `idx` fields live at offset
        /// 2 and are only 2-byte aligned.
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
            let avail_idx = unsafe { Self::guest_u16(self.avail_addr + 2) };
            while self.next_avail != avail_idx {
                let slot = (self.next_avail as usize) % (QUEUE_SIZE as usize);
                let head = unsafe {
                    core::ptr::read_volatile(
                        (self.avail_addr + 4 + (slot * 2) as u64) as *const u16,
                    )
                };
                self.process_chain(head);
                self.next_avail = self.next_avail.wrapping_add(1);
            }
        }

        /// Perform one 2-descriptor command chain and complete
        /// it on the used ring.
        fn process_chain(&mut self, head: u16) {
            let desc_base = self.desc_addr + (head as u64) * 16;
            let read_desc = |i: u16| -> (u64, u32) {
                let at = desc_base + (i as u64) * 16;
                let addr = unsafe { core::ptr::read_volatile(at as *const u64) };
                let len = unsafe { core::ptr::read_volatile((at + 8) as *const u32) };
                (addr, len)
            };
            let (req_addr, req_len) = read_desc(0);
            let (resp_addr, _) = read_desc(1);
            // Copy the request out (the encoding proof), then
            // dispatch on its type.
            let mut req = vec![0u8; req_len as usize];
            unsafe {
                core::ptr::copy_nonoverlapping(
                    req_addr as *const u8,
                    req.as_mut_ptr(),
                    req_len as usize,
                );
            }
            self.last_req = req.clone();
            let rtype = u32::from_le_bytes(req[0..4].try_into().unwrap());
            let (resp_type, resp_len) = if let Some(fail) = self.fail_next.take() {
                (fail, HDR_LEN)
            } else {
                match rtype {
                    cmd::GET_DISPLAY_INFO => {
                        self.write_display_info(resp_addr);
                        (resp::OK_DISPLAY_INFO, QEMU_DISPLAY_INFO_LEN)
                    }
                    cmd::RESOURCE_CREATE_2D => {
                        let id = u32::from_le_bytes(req[24..28].try_into().unwrap());
                        let format = u32::from_le_bytes(req[28..32].try_into().unwrap());
                        let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                        let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                        self.created = Some((id, format, w, h));
                        (resp::OK_NODATA, HDR_LEN)
                    }
                    cmd::RESOURCE_ATTACH_BACKING => {
                        let addr = u64::from_le_bytes(req[32..40].try_into().unwrap());
                        let len = u32::from_le_bytes(req[40..44].try_into().unwrap());
                        self.backing = Some((addr, len));
                        (resp::OK_NODATA, HDR_LEN)
                    }
                    cmd::SET_SCANOUT => {
                        let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                        let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                        let sid = u32::from_le_bytes(req[40..44].try_into().unwrap());
                        let rid = u32::from_le_bytes(req[44..48].try_into().unwrap());
                        self.scanout = Some((sid, rid, w, h));
                        (resp::OK_NODATA, HDR_LEN)
                    }
                    cmd::TRANSFER_TO_HOST_2D => {
                        let x = u32::from_le_bytes(req[24..28].try_into().unwrap());
                        let y = u32::from_le_bytes(req[28..32].try_into().unwrap());
                        let w = u32::from_le_bytes(req[32..36].try_into().unwrap());
                        let h = u32::from_le_bytes(req[36..40].try_into().unwrap());
                        self.transfers.push((x, y, w, h));
                        (resp::OK_NODATA, HDR_LEN)
                    }
                    cmd::RESOURCE_FLUSH => {
                        self.flushes += 1;
                        (resp::OK_NODATA, HDR_LEN)
                    }
                    _ => (resp::ERR_UNSPEC, HDR_LEN),
                }
            };
            // Response header: type, flags 0, fence 0, ctx 0,
            // padding 0. (Display info already wrote its body.)
            unsafe {
                core::ptr::write_volatile(resp_addr as *mut u32, resp_type);
                core::ptr::write_volatile((resp_addr + 4) as *mut u32, 0);
                core::ptr::write_volatile((resp_addr + 8) as *mut u64, 0);
                core::ptr::write_volatile((resp_addr + 16) as *mut u32, 0);
                core::ptr::write_volatile((resp_addr + 20) as *mut u32, 0);
            }
            let used_idx = unsafe { Self::guest_u16(self.used_addr + 2) };
            let used_slot = (used_idx as usize) % (QUEUE_SIZE as usize);
            let elem_at = self.used_addr + 4 + (used_slot * 8) as u64;
            unsafe {
                core::ptr::write_volatile(elem_at as *mut u32, head as u32);
                core::ptr::write_volatile((elem_at + 4) as *mut u32, resp_len as u32);
                core::ptr::write_volatile((self.used_addr + 2) as *mut u16, used_idx + 1);
            }
        }

        /// Write the display-info body into the response buffer:
        /// the 16 scanout entries follow the header directly
        /// (QEMU 8.2.2's form — no `num_scanouts`/`flags` words;
        /// see `DISPLAY_INFO_LEN`), entry 0 from this sim's
        /// configured geometry, the rest zero.
        fn write_display_info(&mut self, resp_addr: u64) {
            unsafe {
                let e0 = resp_addr + 24;
                core::ptr::write_volatile(e0 as *mut u32, 0); // x
                core::ptr::write_volatile((e0 + 4) as *mut u32, 0); // y
                core::ptr::write_volatile((e0 + 8) as *mut u32, self.scanout_w);
                core::ptr::write_volatile((e0 + 12) as *mut u32, self.scanout_h);
                core::ptr::write_volatile(
                    (e0 + 16) as *mut u32,
                    if self.scanout_enabled { 1 } else { 0 },
                );
                core::ptr::write_volatile((e0 + 20) as *mut u32, 0);
                // Entries 1..16 are zero (the response scratch
                // starts zeroed on the driver's first command and
                // the sim only ever writes entry 0 — but zero
                // them explicitly: a reused scratch must not leak
                // a previous geometry into the response).
                for i in 1..MAX_SCANOUTS {
                    let e = resp_addr + 24 + (i * SCANOUT_ENTRY_LEN) as u64;
                    for off in (0..SCANOUT_ENTRY_LEN).step_by(4) {
                        core::ptr::write_volatile((e + off as u64) as *mut u32, 0);
                    }
                }
            }
        }
    }

    // Config offsets: events_read + 0, events_clear + 4,
    // num_scanouts + 8, num_capsets + 12.
    const CONFIG_NUM_SCANOUTS: u32 = reg::CONFIG + 8;
    const CONFIG_NUM_CAPSETS: u32 = reg::CONFIG + 12;

    impl Mmio for SimVirtioGpu {
        fn read_u32(&mut self, offset: u32) -> u32 {
            match offset {
                reg::MAGIC => crate::virtio_mmio::VIRTIO_MMIO_MAGIC,
                reg::VERSION => {
                    if self.legacy {
                        1
                    } else {
                        2
                    }
                },
                reg::DEVICE_ID => VIRTIO_DEV_GPU,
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
                reg::CONFIG => 0, // events_read
                CONFIG_NUM_SCANOUTS => 1,
                CONFIG_NUM_CAPSETS => 0,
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

    fn sim_gpu() -> VirtioGpu<SimVirtioGpu> {
        VirtioGpu::new(SimVirtioGpu::new()).expect("sim device brings up")
    }

    #[test]
    fn init_creates_resource_attaches_backing_and_sets_scanout() {
        let mut gpu = sim_gpu();
        assert_eq!((gpu.width(), gpu.height()), (1024, 768));
        assert_eq!(gpu.framebuffer_len(), 1024 * 768);
        let fb_ptr = gpu.framebuffer_ptr() as u64;
        // VERSION_1 negotiated in the high bank, nothing else.
        let sim = gpu.mmio_mut();
        assert_eq!(sim.drv_hi, 1);
        assert_eq!(sim.drv_lo, 0);
        // DRIVER_OK in the status register.
        assert_eq!(
            sim.status
                & (dev_status::ACKNOWLEDGE
                    | dev_status::DRIVER
                    | dev_status::FEATURES_OK
                    | dev_status::DRIVER_OK),
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK
        );
        // Resource 1, B8G8R8X8, 1024x768; backing is the whole
        // framebuffer; scanout 0 <- resource 1, full size; and
        // the bring-up flushed once (the black screen).
        assert_eq!(sim.created, Some((1, fmt::B8G8R8X8, 1024, 768)));
        let (addr, len) = sim.backing.expect("backing attached");
        assert_eq!(addr, fb_ptr);
        assert_eq!(len, 1024 * 768 * 4);
        assert_eq!(sim.scanout, Some((0, 1, 1024, 768)));
        assert_eq!(sim.transfers, vec![(0, 0, 1024, 768)]);
        assert_eq!(sim.flushes, 1);
    }

    #[test]
    fn display_info_uses_reported_size() {
        let mut sim = SimVirtioGpu::new();
        sim.scanout_w = 1280;
        sim.scanout_h = 800;
        let gpu = VirtioGpu::new(sim).expect("1280x800 brings up");
        assert_eq!((gpu.width(), gpu.height()), (1280, 800));
        assert_eq!(gpu.framebuffer_len(), 1280 * 800);
    }

    #[test]
    fn display_info_fallback_when_scanout_disabled() {
        // Scanout 0 disabled: the spec's 1024x768 fallback.
        let mut sim = SimVirtioGpu::new();
        sim.scanout_enabled = false;
        let gpu = VirtioGpu::new(sim).expect("disabled scanout falls back");
        assert_eq!((gpu.width(), gpu.height()), (1024, 768));
        // Zero size also falls back.
        let mut sim = SimVirtioGpu::new();
        sim.scanout_w = 0;
        sim.scanout_h = 0;
        let gpu = VirtioGpu::new(sim).expect("zero size falls back");
        assert_eq!((gpu.width(), gpu.height()), (1024, 768));
    }

    #[test]
    fn display_too_big_is_rejected() {
        // 1920x1080 needs 8.3 MiB of framebuffer — over the 4 MiB
        // cap, so init fails cleanly instead of eating the heap.
        let mut sim = SimVirtioGpu::new();
        sim.scanout_w = 1920;
        sim.scanout_h = 1080;
        match VirtioGpu::new(sim) {
            Err(GpuError::DisplayTooBig {
                width: 1920,
                height: 1080,
            }) => {}
            other => panic!("expected DisplayTooBig, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn flush_transfers_rect_then_flushes() {
        let mut gpu = sim_gpu();
        // A partial rect: one transfer + one flush, the rect as
        // given (the bring-up's full-screen pair is already
        // recorded ahead of it).
        gpu.flush(8, 16, 64, 32).unwrap();
        let sim = gpu.mmio_mut();
        assert_eq!(sim.transfers, vec![(0, 0, 1024, 768), (8, 16, 64, 32)]);
        assert_eq!(sim.flushes, 2);
        // An out-of-range rect clamps to the display; a fully
        // outside rect is a no-op (no commands sent).
        gpu.flush(1000, 700, 500, 500).unwrap();
        let sim = gpu.mmio_mut();
        assert_eq!(
            sim.transfers.last(),
            Some(&(1000, 700, 24, 68)),
            "clamped to the display edge"
        );
        assert_eq!(sim.flushes, 3);
        let transfers = sim.transfers.len();
        gpu.flush(2000, 2000, 10, 10).unwrap();
        assert_eq!(gpu.mmio_mut().transfers.len(), transfers, "no-op");
        assert_eq!(gpu.mmio_mut().flushes, 3);
        // Writing pixels then flushing shows them (the buffer is
        // the driver's own — the sim never touches it, the
        // transfer is what carries it).
        gpu.framebuffer()[0] = 0x00FF_0000;
        gpu.flush_full().unwrap();
        assert_eq!(gpu.mmio_mut().flushes, 4);
    }

    #[test]
    fn create_2d_command_encoding() {
        // The exact bytes the device saw for RESOURCE_CREATE_2D:
        // header (type, flags 0, fence 0, ctx 0, padding 0) then
        // resource_id 1, format 2 (B8G8R8X8), 1024, 768. The
        // sim records the last request — after init that is the
        // flush, so re-run create through a fresh driver and
        // read the request the sim kept from the create step is
        // not possible; instead the encoding is proven by driving
        // one command by hand: build the request the way
        // `create_2d` does and check the sim's copy byte for byte.
        let mut gpu = sim_gpu();
        // Re-issue create_2d (idempotent on the sim) and read
        // back the request bytes it received.
        gpu.create_2d().unwrap();
        let req = gpu.mmio_mut().last_req.clone();
        assert_eq!(req.len(), 40);
        assert_eq!(u32::from_le_bytes(req[0..4].try_into().unwrap()), 0x0101);
        assert_eq!(u32::from_le_bytes(req[4..8].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(req[8..16].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(req[16..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(req[20..24].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(req[24..28].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(req[28..32].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(req[32..36].try_into().unwrap()), 1024);
        assert_eq!(u32::from_le_bytes(req[36..40].try_into().unwrap()), 768);
    }

    #[test]
    fn error_response_surfaces() {
        let mut sim = SimVirtioGpu::new();
        sim.fail_next = Some(resp::ERR_INVALID_PARAMETER);
        match VirtioGpu::new(sim) {
            Err(GpuError::Response(resp::ERR_INVALID_PARAMETER)) => {}
            other => panic!("expected Response(ERR_INVALID_PARAMETER), got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn dead_device_times_out() {
        let mut sim = SimVirtioGpu::new();
        sim.never_complete = true;
        match VirtioGpu::new(sim) {
            Err(GpuError::Transport(VirtioError::Timeout)) => {}
            other => panic!("expected Timeout, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn wrong_device_and_no_version_1_fail_init() {
        // A block device in the slot: probe rejects it.
        let mut regs = crate::ahci::MockMmio::new(0x100 / 4 + 2);
        regs.write_u32(reg::MAGIC, crate::virtio_mmio::VIRTIO_MMIO_MAGIC);
        regs.write_u32(reg::VERSION, 2);
        regs.write_u32(reg::DEVICE_ID, 2); // block, not gpu
        let mut t = VirtioMmio::new(regs);
        assert_eq!(t.probe(VIRTIO_DEV_GPU), Err(VirtioError::WrongDevice(2)));
        // No VERSION_1 offered: init fails.
        let mut sim2 = SimVirtioGpu::new();
        sim2.features_hi = 0;
        match VirtioGpu::new(sim2) {
            Err(GpuError::Transport(VirtioError::NoVersion1)) => {}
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
        // the device as a page frame number), and the scratch
        // holds the whole display-info response (408 bytes:
        // QEMU 8.2.2's form, no num_scanouts/flags words).
        assert_eq!(core::mem::align_of::<GpuQueueMemory>(), 4096);
        assert_eq!(DISPLAY_INFO_LEN, 408);
        // And the rings sit at the legacy block offsets: desc at
        // +0, avail right after it, used at the first 4096-byte
        // boundary after the avail ring.
        assert_eq!(core::mem::offset_of!(GpuQueueMemory, descs), 0);
        assert_eq!(
            core::mem::offset_of!(GpuQueueMemory, avail),
            QUEUE_SIZE as usize * 16
        );
        assert_eq!(
            core::mem::offset_of!(GpuQueueMemory, used),
            crate::virtio_mmio::legacy_used_offset(QUEUE_SIZE)
        );
    }

    /// A legacy GPU (version 1 sim), brought up by hand: the
    /// test allocates the queue block (so its address is known)
    /// and hands it to the sim BEFORE any command is issued,
    /// then performs the same bring-up steps `VirtioGpu::new`
    /// performs — probe, status dance, feature negotiation
    /// (nothing wanted: no VERSION_1 on a legacy device),
    /// legacy queue setup, display-info query, resource
    /// creation, backing attach, scanout, initial flush — by
    /// calling the driver's own methods in `new()`'s order.
    /// Nothing here is a copy of driver logic; only the
    /// orchestration is spelled out, and it must stay in step
    /// with `new()`.
    ///
    /// Why not just call `new()`? `new()` allocates the queue
    /// internally and issues its first command during init — but
    /// the sim cannot learn the block's address from the 32-bit
    /// QueuePFN the driver writes (the host heap sits above
    /// 2^44, so the PFN truncates the address; QEMU knows the
    /// true address because it is the hypervisor, and the blk
    /// driver's `set_legacy_block` hands it over after init —
    /// but the GPU's init issues commands, so "after init" is
    /// too late). The test must therefore own the queue
    /// allocation. On real hardware the block is in low RAM and
    /// the PFN names it whole, so `new()` works there; the
    /// `legacy_new_reaches_first_command` test below proves
    /// `new()`'s own legacy branch reaches the first command.
    fn sim_gpu_legacy() -> VirtioGpu<SimVirtioGpu> {
        let queue = Box::leak(Box::new(GpuQueueMemory::default()));
        let block = queue as *const GpuQueueMemory as u64;
        let mut sim = SimVirtioGpu::new_legacy();
        sim.set_legacy_block(block);
        sim_gpu_legacy_with(VirtioMmio::new(sim), queue).expect("legacy gpu brings up")
    }

    /// The same bring-up over an already-built transport,
    /// generic over the `Mmio` so the no-`GuestPageSize` test
    /// can run the identical steps with the write swallowed:
    /// probe, status dance, feature negotiation, legacy queue
    /// setup, display-info query, resource creation, backing
    /// attach, scanout, initial flush. The first command's
    /// error is returned (e.g. `Timeout` when the device never
    /// sees the queue) instead of panicking on it.
    fn sim_gpu_legacy_with<M: Mmio>(
        mut transport: VirtioMmio<M>,
        queue: &'static mut GpuQueueMemory,
    ) -> Result<VirtioGpu<M>, GpuError> {
        let block = queue as *const GpuQueueMemory as u64;
        let probe = transport
            .probe(VIRTIO_DEV_GPU)
            .expect("legacy sim probes as a gpu");
        assert!(probe.version.is_legacy(), "sim reports version 1");
        transport.set_status(0);
        transport.set_status(dev_status::ACKNOWLEDGE);
        transport.set_status(dev_status::ACKNOWLEDGE | dev_status::DRIVER);
        let offered = transport.device_features();
        assert_eq!(
            offered & FEAT_VERSION_1,
            0,
            "a legacy device offers no VERSION_1"
        );
        let (accepted, _) = negotiate(offered, 0);
        transport.set_driver_features(accepted);
        transport.set_status(
            dev_status::ACKNOWLEDGE | dev_status::DRIVER | dev_status::FEATURES_OK,
        );
        assert_ne!(
            transport.status() & dev_status::FEATURES_OK,
            0,
            "FEATURES_OK accepted"
        );
        transport.select_queue(0);
        let max = transport.queue_num_max();
        assert!((max as u16) >= QUEUE_SIZE, "queue fits the device");
        transport.setup_queue_legacy(0, QUEUE_SIZE, block);
        transport.set_status(
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK,
        );
        let mut gpu = VirtioGpu {
            transport,
            queue,
            fb: &mut [],
            width: 0,
            height: 0,
            avail_idx: 0,
            used_idx: 0,
        };
        let (width, height) = gpu.display_size()?;
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .expect("display size fits");
        assert!(
            pixels.checked_mul(4).is_some_and(|bytes| bytes <= MAX_FB_BYTES),
            "display fits the framebuffer cap"
        );
        let mut fb_vec: Vec<u32> = Vec::new();
        fb_vec
            .try_reserve_exact(pixels)
            .expect("framebuffer allocation");
        fb_vec.resize(pixels, 0);
        gpu.fb = Box::leak(fb_vec.into_boxed_slice());
        gpu.width = width;
        gpu.height = height;
        gpu.create_2d()?;
        gpu.attach_backing()?;
        gpu.set_scanout()?;
        gpu.flush_full()?;
        Ok(gpu)
    }

    #[test]
    fn legacy_init_succeeds_without_version_1() {
        let mut gpu = sim_gpu_legacy();
        assert_eq!((gpu.width(), gpu.height()), (1024, 768));
        assert_eq!(gpu.framebuffer_len(), 1024 * 768);
        // The queue block is 4096-byte aligned (the legacy
        // block's alignment requirement).
        let block = gpu.queue as *const GpuQueueMemory as u64;
        assert_eq!(block % 4096, 0);
        // DRIVER_OK in the status register, as in modern mode.
        let sim = gpu.mmio_mut();
        assert_eq!(
            sim.status
                & (dev_status::ACKNOWLEDGE
                    | dev_status::DRIVER
                    | dev_status::FEATURES_OK
                    | dev_status::DRIVER_OK),
            dev_status::ACKNOWLEDGE
                | dev_status::DRIVER
                | dev_status::FEATURES_OK
                | dev_status::DRIVER_OK
        );
        // No VERSION_1 was written (the high bank is empty —
        // a legacy device offers none).
        assert_eq!(sim.drv_hi, 0);
        assert_eq!(sim.drv_lo, 0);
        // The queue was programmed the legacy way: QueueNum,
        // QueueAlign 4096, and the block's PFN — and the sim
        // derived the ring addresses from the block: desc at
        // the block, avail right after it, used at +4096.
        assert_eq!(sim.queue_num, QUEUE_SIZE as u32);
        assert_eq!(sim.queue_align, 4096);
        assert_eq!(sim.queue_pfn, (block >> 12) as u32);
        // The driver wrote GuestPageSize 4096 before QueuePFN
        // (shift 12), so the device placed the queue at
        // PFN << 12 — the block as a PFN can name it (the host
        // block sits above 2^44, so the 32-bit PFN truncates
        // it; see `legacy_queue_placed`).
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
    fn legacy_init_creates_resource_attaches_backing_and_sets_scanout() {
        // The control queue works end to end in legacy mode:
        // the bring-up's display-info query, resource creation,
        // backing attach, scanout, and initial flush all
        // complete over the legacy-programmed rings.
        let mut gpu = sim_gpu_legacy();
        assert_eq!((gpu.width(), gpu.height()), (1024, 768));
        assert_eq!(gpu.framebuffer_len(), 1024 * 768);
        let fb_ptr = gpu.framebuffer_ptr() as u64;
        assert_eq!(gpu.mmio_mut().created, Some((1, fmt::B8G8R8X8, 1024, 768)));
        let (addr, len) = gpu
            .mmio_mut()
            .backing
            .expect("backing attached");
        assert_eq!(addr, fb_ptr);
        assert_eq!(len, 1024 * 768 * 4);
        assert_eq!(gpu.mmio_mut().scanout, Some((0, 1, 1024, 768)));
        assert_eq!(gpu.mmio_mut().transfers, vec![(0, 0, 1024, 768)]);
        assert_eq!(gpu.mmio_mut().flushes, 1);
        // And a later paint still flows over the legacy queue.
        gpu.flush(8, 16, 64, 32).unwrap();
        let sim = gpu.mmio_mut();
        assert_eq!(sim.transfers, vec![(0, 0, 1024, 768), (8, 16, 64, 32)]);
        assert_eq!(sim.flushes, 2);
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
        // complete: boot19's `Transport(Timeout)` on the
        // display-size query.
        let mut sim = SimVirtioGpu::new_legacy();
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
        let mut sim = SimVirtioGpu::new_legacy();
        sim.write_u32(reg::GUEST_PAGE_SIZE, 4096);
        assert_eq!(sim.guest_page_shift, 12);
        sim.write_u32(reg::QUEUE_SEL, 0);
        sim.write_u32(reg::QUEUE_NUM, QUEUE_SIZE as u32);
        sim.write_u32(reg::QUEUE_ALIGN, 4096);
        sim.write_u32(reg::QUEUE_PFN, pfn);
        sim.set_legacy_block(block);
        assert_eq!(sim.legacy_queue_base, block);
        assert!(sim.legacy_queue_placed());

        // A device reset (Status = 0) clears the shift again.
        sim.write_u32(reg::STATUS, 0);
        assert_eq!(sim.guest_page_shift, 0);
    }

    #[test]
    fn legacy_display_query_times_out_without_guest_page_size() {
        // Boot19, in miniature: the same bring-up steps as
        // `sim_gpu_legacy`, but the device never sees the
        // GuestPageSize write (swallowed by `NoGuestPageSize`),
        // so the queue lands at the raw PFN and the first
        // command — the display-size query — times out:
        // `gpu: no display (Init(Transport(Timeout)))` on the
        // boot line. The fixed driver (the
        // `legacy_init_creates_resource_attaches_backing_and_sets_scanout`
        // test) completes the same query.
        let queue = Box::leak(Box::new(GpuQueueMemory::default()));
        let block = queue as *const GpuQueueMemory as u64;
        let mut sim = SimVirtioGpu::new_legacy();
        sim.set_legacy_block(block);
        let transport = VirtioMmio::new(NoGuestPageSize::new(sim));
        match sim_gpu_legacy_with(transport, queue) {
            Err(GpuError::Transport(VirtioError::Timeout)) => {}
            other => panic!(
                "expected Timeout at the first legacy command, got {:?}",
                other.map(|_| ())
            ),
        }
    }

    #[test]
    fn legacy_new_reaches_first_command() {
        // `VirtioGpu::new` over a legacy sim: the legacy branch
        // must get past probe (version 1 accepted), feature
        // negotiation (no VERSION_1 required or wanted), and
        // legacy queue setup, and reach the first command — the
        // only step that can fail on the host is that command
        // itself, because the sim cannot know the queue block's
        // address during init (the 32-bit PFN truncates it; see
        // `sim_gpu_legacy`). So the expected outcome here is
        // `Timeout` at the display-size query, not a bring-up
        // rejection: `NoVersion1`, `FeaturesRejected`,
        // `QueueTooSmall`, `WrongDevice`, or
        // `UnsupportedVersion` would all mean the legacy branch
        // itself is broken. On real hardware the block is in low
        // RAM, the PFN names it whole, and this same path
        // completes — which `sim_gpu_legacy` proves over the
        // legacy-programmed rings.
        match VirtioGpu::new(SimVirtioGpu::new_legacy()) {
            Err(GpuError::Transport(VirtioError::Timeout)) => {}
            other => panic!(
                "expected Timeout at the first legacy command, got {:?}",
                other.map(|_| ())
            ),
        }
    }
}
