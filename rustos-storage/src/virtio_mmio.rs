//! The virtio-mmio transport (Phase 5 of the RISC-V port).
//!
//! How a virtio device is reached on QEMU's `virt` machine: not
//! over PCI (there is no PCI enumeration in the riscv boot — the
//! `virt` machine does have a PCIe ECAM, but the virtio devices
//! are also presented as fixed MMIO slots at `0x10001000` +
//! `i * 0x1000`, IRQ `1 + i`, discovered from the DTB — see
//! `rustos-hal`'s `dtb` module), but as a 4 KiB register block
//! per device, defined by the virtio 1.x MMIO specification.
//!
//! The register map (all little-endian dwords, offsets from the
//! slot base):
//!
//! ```text
//! 0x000 MagicValue      0x74726976 ("virt")
//! 0x004 Version         1 = legacy, 2 = modern (this driver: both —
//!                       see [`TransportVersion`]; legacy queues are
//!                       programmed with QueueNum/QueueAlign/QueuePFN,
//!                       modern ones with Desc/Avail/Used + QueueReady)
//! 0x008 DeviceID        2 = block, 1 = network, …
//! 0x00c VendorID        0x1AF4
//! 0x010 DeviceFeatures  (bank selected by DeviceFeaturesSel)
//! 0x014 DeviceFeaturesSel
//! 0x020 DriverFeatures  (bank selected by DriverFeaturesSel)
//! 0x024 DriverFeaturesSel
//! 0x028 GuestPageSize   legacy only: the guest page size the
//!                       device uses to turn a QueuePFN into a
//!                       queue address (PFN << ctz32(value)) —
//!                       QEMU defaults its shift to 0, so a
//!                       driver that never writes this register
//!                       gets its queues placed at the raw PFN
//!                       (boot19: every first queue I/O timed
//!                       out on all four devices). Written by
//!                       `setup_queue_legacy` before QueuePFN.
//! 0x030 QueueSel        which queue the Queue* registers address
//! 0x034 QueueNumMax     largest queue size the device supports
//! 0x038 QueueNum        queue size the driver requests
//! 0x03c QueueAlign      legacy only: used-ring alignment (4096)
//! 0x040 QueuePFN        legacy only: queue block page frame number
//! 0x044 QueueReady      1 = the queue is live (modern only)
//! 0x050 QueueNotify     write the queue index to kick the device
//! 0x060 InterruptStatus (read) / InterruptACK (write)
//! 0x070 Status          ACKNOWLEDGE | DRIVER | DRIVER_OK | FEATURES_OK | …
//! 0x080 QueueDescLow / 0x084 QueueDescHigh
//! 0x090 QueueDriverLow / 0x094 QueueDriverHigh
//! 0x0a0 QueueDeviceLow / 0x0a4 QueueDeviceHigh
//! 0x0fc ConfigGeneration
//! 0x100 Config          device-specific config (blk: capacity u64)
//! ```
//!
//! The driver is generic over [`Mmio`] (the same dword-MMIO trait
//! the AHCI driver uses — see [`crate::ahci::Mmio`]) so host tests
//! drive it against a simulated device ([`SimVirtioBlkMmio`] in
//! `virtio_blk.rs`'s test module), and the kernel supplies the
//! real mapping (a volatile pointer into the identity-mapped
//! device megapages — the virtio slots sit in the low 1 GiB,
//! covered by the Sv39 identity map's device pages).
//!
//! Init sequence (the spec's, in order): reset (`Status` = 0) →
//! `ACKNOWLEDGE` → `DRIVER` → read device features → write driver
//! features → `FEATURES_OK` → re-read `Status` and confirm the
//! device kept `FEATURES_OK` → set up each queue (modern: select,
//! size, descriptor/available/used addresses, `QueueReady` = 1;
//! legacy: select, size, `QueueAlign` = 4096, `GuestPageSize`
//! = 4096 (so the device turns the PFN into PFN << 12), then
//! `QueuePFN` — the queue block's page frame number, which
//! activates the queue) → `DRIVER_OK`. Any step that reads back
//! wrong is an error, not a retry: a device that will not negotiate
//! will not negotiate on the second try either, and a boot that hangs
//! here is worse than a boot that says why it has no disk.

use crate::ahci::Mmio;

/// The virtio-mmio magic: "virt" in little-endian ASCII.
pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
/// Legacy transport version: the device speaks the virtio 0.9
/// queue layout (QueueNum/QueueAlign/QueuePFN, one contiguous
/// block per queue). the reference QEMU setup reports 1 on every slot — the
/// "QEMU reports 2" assumption the driver used to carry was
/// wrong for his box (probe-dump, three boots).
pub const VIRTIO_MMIO_VERSION_LEGACY: u32 = 1;
/// Modern (virtio 1.x) transport version: separate 64-bit
/// Desc/Avail/Used addresses + QueueReady.
pub const VIRTIO_MMIO_VERSION_MODERN: u32 = 2;

/// Which transport version a slot negotiated. The probe records
/// it; the queue setup and the feature negotiation branch on it.
/// The split-virtqueue ring FORMAT (descriptors, avail, used)
/// is identical in both modes — only the addressing and the
/// programming step differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportVersion {
    /// Legacy virtio (transport version 1).
    Legacy,
    /// Modern virtio 1.x (transport version 2).
    Modern,
}

impl TransportVersion {
    /// The version number the device reported, or `None` for a
    /// version this driver does not speak (0, 3, …).
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            VIRTIO_MMIO_VERSION_LEGACY => Some(Self::Legacy),
            VIRTIO_MMIO_VERSION_MODERN => Some(Self::Modern),
            _ => None,
        }
    }

    /// True for legacy (version 1) devices.
    pub const fn is_legacy(self) -> bool {
        matches!(self, Self::Legacy)
    }
}

/// What [`VirtioMmio::probe`] found: the device ID it checked
/// against `want`, and the transport version the slot
/// negotiated. The device drivers branch on `version` (legacy
/// queue programming, no `VERSION_1` feature requirement); the
/// kernel probes return `device_id` to their slot finders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeResult {
    /// The device ID read from the slot.
    pub device_id: u32,
    /// The transport version the slot negotiated.
    pub version: TransportVersion,
}

/// Legacy queue alignment (bytes): the used ring sits at the
/// first 4096-byte boundary after the avail ring, and the queue
/// block itself is 4096-byte aligned (it is handed to the device
/// as a page frame number).
pub const LEGACY_QUEUE_ALIGN: u32 = 4096;

/// Offset of the used ring inside a legacy queue block: the
/// first [`LEGACY_QUEUE_ALIGN`] boundary after the descriptor
/// table (`queue_size` × 16 bytes) and the avail ring (4 +
/// `queue_size` × 2 + 2 bytes). The queue-memory structs lay
/// their `used` ring at exactly this offset (pinned by a
/// compile-time `offset_of!` assert in each driver) so the
/// device derives the same address from the block's PFN.
pub const fn legacy_used_offset(queue_size: u16) -> usize {
    let desc = queue_size as usize * 16;
    let avail = 4 + queue_size as usize * 2 + 2;
    (desc + avail).div_ceil(LEGACY_QUEUE_ALIGN as usize) * LEGACY_QUEUE_ALIGN as usize
}

/// Size of a legacy queue block: the used ring's offset plus
/// the used ring itself (4 + `queue_size` × 8 + 2 bytes).
pub const fn legacy_block_size(queue_size: u16) -> usize {
    legacy_used_offset(queue_size) + 4 + queue_size as usize * 8 + 2
}

/// Virtio device IDs (spec §5): 1 = network, 2 = block, 16 = GPU, 18 = input.
pub const VIRTIO_DEV_NET: u32 = 1;
pub const VIRTIO_DEV_BLK: u32 = 2;
pub const VIRTIO_DEV_GPU: u32 = 16;
pub const VIRTIO_DEV_INPUT: u32 = 18;

/// Device status bits, written to the Status register in order
/// (spec §3.1): ACKNOWLEDGE → DRIVER → FEATURES_OK → DRIVER_OK.
/// The device may set DEVICE_NEEDS_RESET (a failed init is then
/// visible in the boot line); FAILED is what the driver writes
/// when it gives up.
pub mod status {
    pub const ACKNOWLEDGE: u8 = 1;
    pub const DRIVER: u8 = 2;
    pub const DRIVER_OK: u8 = 4;
    pub const FEATURES_OK: u8 = 8;
    pub const DEVICE_NEEDS_RESET: u8 = 64;
    pub const FAILED: u8 = 128;
}

/// Feature bit every virtio 1.x device offers (bit 32, read from
/// the high feature bank): the transport itself is modern.
pub const FEAT_VERSION_1: u64 = 1 << 32;

/// Virtio-mmio register offsets (spec §4.2.2).
pub mod reg {
    pub const MAGIC: u32 = 0x000;
    pub const VERSION: u32 = 0x004;
    pub const DEVICE_ID: u32 = 0x008;
    pub const VENDOR_ID: u32 = 0x00c;
    pub const DEVICE_FEATURES: u32 = 0x010;
    pub const DEVICE_FEATURES_SEL: u32 = 0x014;
    pub const DRIVER_FEATURES: u32 = 0x020;
    pub const DRIVER_FEATURES_SEL: u32 = 0x024;
    /// Legacy only: the guest page size. The device turns a
    /// QueuePFN into a queue address as PFN << ctz32(value), so
    /// the driver must write its page size (4096) here before
    /// programming any legacy queue — QEMU keeps the shift at 0
    /// until this write, and with shift 0 the queue lands at the
    /// raw PFN (unmapped low memory) instead of PFN << 12.
    pub const GUEST_PAGE_SIZE: u32 = 0x028;
    pub const QUEUE_SEL: u32 = 0x030;
    pub const QUEUE_NUM_MAX: u32 = 0x034;
    pub const QUEUE_NUM: u32 = 0x038;
    pub const QUEUE_ALIGN: u32 = 0x03c;
    pub const QUEUE_PFN: u32 = 0x040;
    pub const QUEUE_READY: u32 = 0x044;
    pub const QUEUE_NOTIFY: u32 = 0x050;
    pub const INTERRUPT_STATUS: u32 = 0x060;
    pub const INTERRUPT_ACK: u32 = 0x064;
    pub const STATUS: u32 = 0x070;
    pub const QUEUE_DESC_LOW: u32 = 0x080;
    pub const QUEUE_DESC_HIGH: u32 = 0x084;
    pub const QUEUE_DRIVER_LOW: u32 = 0x090;
    pub const QUEUE_DRIVER_HIGH: u32 = 0x094;
    pub const QUEUE_DEVICE_LOW: u32 = 0x0a0;
    pub const QUEUE_DEVICE_HIGH: u32 = 0x0a4;
    pub const CONFIG: u32 = 0x100;
}

/// Why the virtio-mmio transport could not be brought up. Every
/// variant is a boot-line message on the kernel side, not a
/// panic: no disk is a degraded boot, not a dead one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtioError {
    /// The slot's magic is not "virt" — nothing is there, or the
    /// base address is wrong.
    BadMagic,
    /// The device reports a transport version this driver does
    /// not speak (neither legacy 1 nor modern 2).
    UnsupportedVersion(u32),
    /// The slot is a virtio device, but not the kind the caller
    /// asked for (the device ID is attached for the boot line).
    WrongDevice(u32),
    /// A modern-mode device that does not offer `VERSION_1` —
    /// it is not a virtio 1.x device, so the modern queue layout
    /// does not apply. Legacy devices never offer this bit and
    /// are not checked for it (the device drivers skip the
    /// check when the negotiated version is legacy).
    NoVersion1,
    /// The device rejected the negotiated features (it cleared
    /// `FEATURES_OK` when the driver re-read `Status`).
    FeaturesRejected,
    /// The queue the driver asked for is bigger than
    /// `QueueNumMax`.
    QueueTooSmall,
    /// A request was published and notified, but the device never
    /// completed it (bounded poll — a dead device is an error,
    /// not a hung boot).
    Timeout,
    /// The device completed a request with a non-zero status byte
    /// (the status byte is attached).
    DeviceStatus(u8),
    /// A sector range past the end of the device.
    OutOfRange,
    /// The caller's buffer is not a whole number of sectors.
    BadBuffer,
    /// The device does not offer a feature the driver requires
    /// (the missing feature bits are attached) — e.g. a
    /// virtio-net device without the MAC feature has no address
    /// to report. Added in Phase 7: the net driver is the first
    /// that requires a feature beyond `VERSION_1`.
    MissingFeature(u64),
    /// A frame bigger than the driver's maximum (1514 bytes: a
    /// 1500-byte MTU plus the 14-byte Ethernet header). Added in
    /// Phase 7: the net driver is the first with a bounded frame,
    /// not a bounded sector count.
    FrameTooBig,
}

/// The virtio-mmio transport: one device's register block, behind
/// the [`Mmio`] trait. The transport owns no queue memory — the
/// device driver ([`crate::virtio_blk::VirtioBlkDisk`]) owns the
/// queues and hands this transport the addresses to program.
pub struct VirtioMmio<M: Mmio> {
    mmio: M,
}

impl<M: Mmio> VirtioMmio<M> {
    /// Wrap the register block at a slot base. No hardware is
    /// touched here — [`probe`](Self::probe) does the first read.
    pub fn new(mmio: M) -> Self {
        Self { mmio }
    }

    /// Read the magic and version, and check the device ID is
    /// `want` (2 for block). Returns the device ID and the
    /// negotiated transport version on success. This is the
    /// probe: a slot with no device reads back 0s (or garbage),
    /// which fails here as `BadMagic` before any other register
    /// is touched; a version other than 1 or 2 fails as
    /// `UnsupportedVersion`.
    pub fn probe(&mut self, want: u32) -> Result<ProbeResult, VirtioError> {
        let magic = self.mmio.read_u32(reg::MAGIC);
        if magic != VIRTIO_MMIO_MAGIC {
            return Err(VirtioError::BadMagic);
        }
        let version = self.mmio.read_u32(reg::VERSION);
        let version = match TransportVersion::from_u32(version) {
            Some(v) => v,
            None => return Err(VirtioError::UnsupportedVersion(version)),
        };
        let device_id = self.mmio.read_u32(reg::DEVICE_ID);
        if device_id != want {
            return Err(VirtioError::WrongDevice(device_id));
        }
        Ok(ProbeResult {
            device_id,
            version,
        })
    }

    /// Read the 64-bit feature set: bank 0 (features 0–31) in the
    /// low half, bank 1 (features 32–63) in the high half.
    pub fn device_features(&mut self) -> u64 {
        self.mmio.write_u32(reg::DEVICE_FEATURES_SEL, 0);
        let lo = self.mmio.read_u32(reg::DEVICE_FEATURES) as u64;
        self.mmio.write_u32(reg::DEVICE_FEATURES_SEL, 1);
        let hi = self.mmio.read_u32(reg::DEVICE_FEATURES) as u64;
        lo | (hi << 32)
    }

    /// Write the 64-bit driver feature set, split across the two
    /// banks the same way.
    pub fn set_driver_features(&mut self, features: u64) {
        self.mmio.write_u32(reg::DRIVER_FEATURES_SEL, 0);
        self.mmio.write_u32(reg::DRIVER_FEATURES, features as u32);
        self.mmio.write_u32(reg::DRIVER_FEATURES_SEL, 1);
        self.mmio
            .write_u32(reg::DRIVER_FEATURES, (features >> 32) as u32);
    }

    /// The device status byte.
    pub fn status(&mut self) -> u8 {
        self.mmio.read_u32(reg::STATUS) as u8
    }

    /// Write the device status byte (the init dance writes it one
    /// bit at a time; a reset writes 0).
    pub fn set_status(&mut self, value: u8) {
        self.mmio.write_u32(reg::STATUS, value as u32);
    }

    /// The pending interrupt bits (InterruptStatus register):
    /// bit 0 is a used-buffer notification, bit 1 a
    /// configuration change.
    pub fn interrupt_status(&mut self) -> u32 {
        self.mmio.read_u32(reg::INTERRUPT_STATUS)
    }

    /// Acknowledge (and so clear) pending interrupt bits.
    pub fn ack_interrupt(&mut self, bits: u32) {
        self.mmio.write_u32(reg::INTERRUPT_ACK, bits);
    }

    /// Select queue `idx` (all following `Queue*` registers
    /// address it). The device selects queue 0 after reset, but
    /// selecting explicitly is one line and does not rely on it.
    pub fn select_queue(&mut self, idx: u32) {
        self.mmio.write_u32(reg::QUEUE_SEL, idx);
    }

    /// The largest queue size the device supports for the
    /// currently selected queue.
    pub fn queue_num_max(&mut self) -> u32 {
        self.mmio.read_u32(reg::QUEUE_NUM_MAX)
    }

    /// Select queue `idx` (all following `Queue*` registers
    /// address it), set its size, program its three addresses
    /// (descriptor table, available ring, used ring), and mark it
    /// ready. `queue_size` must be a power of two and no bigger
    /// than `QueueNumMax` — the caller checks the max first.
    pub fn setup_queue(&mut self, idx: u32, queue_size: u16, desc: u64, avail: u64, used: u64) {
        self.mmio.write_u32(reg::QUEUE_SEL, idx);
        self.mmio.write_u32(reg::QUEUE_NUM, queue_size as u32);
        self.mmio.write_u32(reg::QUEUE_DESC_LOW, desc as u32);
        self.mmio.write_u32(reg::QUEUE_DESC_HIGH, (desc >> 32) as u32);
        self.mmio.write_u32(reg::QUEUE_DRIVER_LOW, avail as u32);
        self.mmio.write_u32(reg::QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
        self.mmio.write_u32(reg::QUEUE_DEVICE_LOW, used as u32);
        self.mmio.write_u32(reg::QUEUE_DEVICE_HIGH, (used >> 32) as u32);
        self.mmio.write_u32(reg::QUEUE_READY, 1);
    }

    /// Legacy queue setup (transport version 1): select queue
    /// `idx`, set its size, write `QueueAlign` (4096), write
    /// `GuestPageSize` (4096 — the device turns the PFN into a
    /// queue address as PFN << ctz32(GuestPageSize), and QEMU
    /// keeps that shift at 0 until this register is written, so
    /// without this write the queue lands at the raw PFN and
    /// every I/O times out: boot19's `Disk(Timeout)` /
    /// `Transport(Timeout)` / ping I/O error on all four
    /// devices), then the queue block's page frame number —
    /// writing `QueuePFN` activates the queue (there is no
    /// `QueueReady` in legacy mode). `block` is the physical
    /// address of the queue's one contiguous block: it must be
    /// 4096-byte aligned, hold the descriptor table at +0 and
    /// the avail ring right after it, with the used ring at
    /// `legacy_used_offset(queue_size)` (the queue-memory
    /// structs lay their rings out exactly that way).
    /// `queue_size` must be a power of two and no bigger than
    /// `QueueNumMax` — the caller checks the max first. The PFN
    /// is a 32-bit register, so the block must sit below 2^44
    /// (the kernel's queue memory is on the heap in low RAM —
    /// always true there). This runs after the `set_status(0)`
    /// reset in every driver, so the GuestPageSize write here
    /// also covers a device reset clearing the shift.
    pub fn setup_queue_legacy(&mut self, idx: u32, queue_size: u16, block: u64) {
        self.mmio.write_u32(reg::QUEUE_SEL, idx);
        self.mmio.write_u32(reg::QUEUE_NUM, queue_size as u32);
        self.mmio.write_u32(reg::QUEUE_ALIGN, LEGACY_QUEUE_ALIGN);
        self.mmio
            .write_u32(reg::GUEST_PAGE_SIZE, LEGACY_QUEUE_ALIGN);
        self.mmio.write_u32(reg::QUEUE_PFN, (block >> 12) as u32);
    }

    /// Kick the device: queue `idx` has a new available entry.
    pub fn notify(&mut self, idx: u32) {
        self.mmio.write_u32(reg::QUEUE_NOTIFY, idx);
    }

    /// Read `len` bytes of device config starting at `offset`
    /// (the blk capacity lives at config + 0). Config reads are
    /// dwords; a trailing partial dword is read as a dword and
    /// sliced.
    pub fn read_config(&mut self, offset: u32, out: &mut [u8]) {
        let mut i = 0;
        while i < out.len() {
            let word = self.mmio.read_u32(reg::CONFIG + offset + i as u32);
            let bytes = word.to_le_bytes();
            let take = (out.len() - i).min(4);
            out[i..i + take].copy_from_slice(&bytes[..take]);
            i += take;
        }
    }

    /// Write `data` bytes of device config starting at
    /// `offset`. Config writes are dwords, like the reads; a
    /// trailing partial dword is read-modify-written so the
    /// bytes past the write are left unchanged. (The input
    /// driver writes `select`/`subsel` at config + 0 this way —
    /// the spec forbids it writing any other config field, so
    /// the neighbouring bytes must come back exactly as read.)
    pub fn write_config(&mut self, offset: u32, data: &[u8]) {
        let mut i = 0;
        while i < data.len() {
            let take = (data.len() - i).min(4);
            let mut word = [0u8; 4];
            word[..take].copy_from_slice(&data[i..i + take]);
            if take < 4 {
                let cur = self.mmio.read_u32(reg::CONFIG + offset + i as u32);
                let cur_bytes = cur.to_le_bytes();
                word[take..].copy_from_slice(&cur_bytes[take..]);
            }
            self.mmio
                .write_u32(reg::CONFIG + offset + i as u32, u32::from_le_bytes(word));
            i += take;
        }
    }

    /// The register block, for tests (a host-test seam: the
    /// simulated-device tests in `virtio_blk.rs` inject failures
    /// through it).
    #[cfg(test)]
    pub fn mmio_mut(&mut self) -> &mut M {
        &mut self.mmio
    }
}

/// Negotiate features: accept every wanted feature the device
/// offers, and report which wanted features it lacks. (The same
/// rule as `rustos-nic`'s virtio `negotiate` — the queue math
/// there is the reference for the ring layout in `virtio_blk` —
/// but this crate does not depend on the nic crate, so the
/// one-line rule lives here too.)
pub fn negotiate(device_features: u64, wanted: u64) -> (u64, u64) {
    let accepted = device_features & wanted;
    (accepted, wanted & !device_features)
}

/// Test-only [`Mmio`] wrapper that swallows `GuestPageSize`
/// writes: the driver under test runs its real init path
/// (including `setup_queue_legacy`), but the simulated device
/// never sees the page-size write — its `guest_page_shift`
/// stays 0, exactly the pre-fix driver on real QEMU (boot19:
/// every first queue I/O timed out on all four devices).
/// The legacy tests use it to prove the old driver times out
/// and the fixed driver does not, without hand-rolling init.
/// Everything else is forwarded untouched.
#[cfg(test)]
pub struct NoGuestPageSize<M: Mmio>(M);

#[cfg(test)]
impl<M: Mmio> NoGuestPageSize<M> {
    /// Wrap `inner`, swallowing its `GuestPageSize` writes.
    pub fn new(inner: M) -> Self {
        Self(inner)
    }

    /// The wrapped device, for the `set_legacy_block` seam and
    /// assertions on what the driver wrote.
    pub fn inner(&mut self) -> &mut M {
        &mut self.0
    }
}

#[cfg(test)]
impl<M: Mmio> Mmio for NoGuestPageSize<M> {
    fn read_u32(&mut self, offset: u32) -> u32 {
        self.0.read_u32(offset)
    }

    fn write_u32(&mut self, offset: u32, value: u32) {
        if offset == reg::GUEST_PAGE_SIZE {
            return;
        }
        self.0.write_u32(offset, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ahci::MockMmio;

    /// A register block that answers like a modern virtio-blk
    /// device (magic, version 2, device 2, VERSION_1 offered).
    /// `MockMmio` is a flat dword array indexed by offset/4, so
    /// the test writes the values into it directly.
    fn blk_regs() -> MockMmio {
        let mut m = MockMmio::new(0x100 / 4 + 2);
        m.write_u32(reg::MAGIC, VIRTIO_MMIO_MAGIC);
        m.write_u32(reg::VERSION, 2);
        m.write_u32(reg::DEVICE_ID, VIRTIO_DEV_BLK);
        m.write_u32(reg::DEVICE_FEATURES_SEL, 0);
        m
    }

    #[test]
    fn probe_accepts_a_modern_block_device() {
        let mut t = VirtioMmio::new(blk_regs());
        assert_eq!(
            t.probe(VIRTIO_DEV_BLK),
            Ok(ProbeResult {
                device_id: VIRTIO_DEV_BLK,
                version: TransportVersion::Modern,
            })
        );
    }

    #[test]
    fn probe_accepts_a_legacy_block_device() {
        // the reference QEMU setup reports version 1 on every slot: the
        // probe must accept it as a legacy negotiation, not
        // reject it (the probe-dump verdict was BAD_VERSION on
        // all 8 slots because version 1 was refused).
        let mut regs = blk_regs();
        regs.write_u32(reg::VERSION, 1);
        let mut t = VirtioMmio::new(regs);
        assert_eq!(
            t.probe(VIRTIO_DEV_BLK),
            Ok(ProbeResult {
                device_id: VIRTIO_DEV_BLK,
                version: TransportVersion::Legacy,
            })
        );
    }

    #[test]
    fn probe_rejects_bad_magic_unsupported_version_and_wrong_device() {
        let mut regs = blk_regs();
        regs.write_u32(reg::MAGIC, 0xdead_beef);
        assert_eq!(
            VirtioMmio::new(regs).probe(VIRTIO_DEV_BLK),
            Err(VirtioError::BadMagic)
        );
        // Version 1 is legacy (accepted); 0 and 3 are not a
        // version this driver speaks.
        for bad in [0u32, 3u32] {
            let mut regs = blk_regs();
            regs.write_u32(reg::VERSION, bad);
            assert_eq!(
                VirtioMmio::new(regs).probe(VIRTIO_DEV_BLK),
                Err(VirtioError::UnsupportedVersion(bad))
            );
        }
        let mut regs = blk_regs();
        regs.write_u32(reg::DEVICE_ID, VIRTIO_DEV_NET);
        assert_eq!(
            VirtioMmio::new(regs).probe(VIRTIO_DEV_BLK),
            Err(VirtioError::WrongDevice(VIRTIO_DEV_NET))
        );
    }

    #[test]
    fn legacy_setup_writes_num_align_page_size_and_pfn_not_ready() {
        let mut t = VirtioMmio::new(blk_regs());
        // A 4096-aligned block at a known address (the PFN is
        // the block >> 12).
        t.setup_queue_legacy(0, 16, 0x80_0040_1000);
        assert_eq!(t.mmio.get(reg::QUEUE_SEL), 0);
        assert_eq!(t.mmio.get(reg::QUEUE_NUM), 16);
        assert_eq!(t.mmio.get(reg::QUEUE_ALIGN), 4096);
        // The GuestPageSize write is what makes the device turn
        // the PFN into PFN << 12: without it QEMU keeps its
        // page shift at 0 and the queue lands at the raw PFN
        // (boot19 — every first queue I/O timed out).
        assert_eq!(t.mmio.get(reg::GUEST_PAGE_SIZE), 4096);
        assert_eq!(t.mmio.get(reg::QUEUE_PFN), 0x80_0040_1);
        // Legacy has no QueueReady: the ready cell is untouched.
        assert_eq!(t.mmio.get(reg::QUEUE_READY), 0);
        // And none of the modern address registers were written.
        assert_eq!(t.mmio.get(reg::QUEUE_DESC_LOW), 0);
        assert_eq!(t.mmio.get(reg::QUEUE_DRIVER_LOW), 0);
        assert_eq!(t.mmio.get(reg::QUEUE_DEVICE_LOW), 0);
    }

    #[test]
    fn legacy_used_offset_is_the_first_4k_boundary_after_avail() {
        // 16 descriptors: desc 256 + avail 38 = 294 → used at 4096.
        assert_eq!(legacy_used_offset(16), 4096);
        // 64 descriptors: desc 1024 + avail 134 = 1158 → used at 4096.
        assert_eq!(legacy_used_offset(64), 4096);
        // 8 descriptors: desc 128 + avail 22 = 150 → used at 4096.
        assert_eq!(legacy_used_offset(8), 4096);
        // A queue big enough to push the avail ring past 4 KiB
        // moves the used ring to the next boundary.
        assert_eq!(legacy_used_offset(256), 8192);
        assert_eq!(legacy_block_size(16), 4096 + 134);
    }

    #[test]
    fn driver_features_split_across_banks() {
        // `set_driver_features` writes the low half under select 0
        // and the high half under select 1. The flat mock shares
        // one cell between the banks, so the last write wins — the
        // assertion pins that the high half (VERSION_1's bit) is
        // what lands when it is the only bit set. A low-only
        // feature would be overwritten by the high write (0) in
        // this mock, so it is not asserted here; the banked write
        // is exercised for real by the SimVirtioBlk device tests
        // in virtio_blk.rs (`init_negotiates_version_1_and_flush`
        // checks both banks).
        let mut t = VirtioMmio::new(blk_regs());
        t.set_driver_features(FEAT_VERSION_1);
        assert_eq!(t.mmio.get(reg::DRIVER_FEATURES), 1);
    }

    #[test]
    fn negotiate_accepts_only_offered() {
        let device = FEAT_VERSION_1 | (1 << 9);
        let wanted = FEAT_VERSION_1 | (1 << 5);
        let (accepted, missing) = negotiate(device, wanted);
        assert_eq!(accepted, FEAT_VERSION_1);
        assert_eq!(missing, 1 << 5);
    }
}
