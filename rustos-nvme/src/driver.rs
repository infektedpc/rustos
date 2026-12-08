//! The NVMe driver: controller init sequence, namespace discovery,
//! and block I/O.
//!
//! Init sequence (NVMe 1.4, section 7.6.1):
//!
//! ```text
//! 1. CC.EN = 0, wait for CSTS.RDY = 0        (controller disabled)
//! 2. Set AQA, ASQ, ACQ                       (admin queues)
//! 3. CC.EN = 1, wait for CSTS.RDY = 1        (controller enabled)
//! 4. Identify Controller (admin, CNS=1)
//! 5. Create I/O CQ 1, Create I/O SQ 1        (admin)
//! 6. Identify Namespace 1 (admin, CNS=0)
//! 7. Namespace size + LBA format -> block size / block count
//! ```
//!
//! The driver is generic over two traits so it is host-testable:
//!
//! * `NvmeBackend` — submits commands and delivers completions. The
//!   real backend drives a `QueuePair` and rings doorbells; the mock
//!   backend (used in tests) completes commands synchronously and
//!   performs the data transfer itself, treating the PRP address as
//!   a host pointer (valid in tests because the buffers are real host
//!   memory — see `MockBackend`).
//! * `Dma` — translates a host buffer pointer into the physical
//!   address the controller must DMA to. `IdentityDma` returns the
//!   pointer as-is (identity-mapped kernel); a real kernel supplies
//!   its frame allocator's translation here.

use crate::block::BlockDevice;
use crate::commands::{
    create_io_cq, create_io_sq, flush as flush_cmd, identify, io_read, io_write,
    IdentifyController, IdentifyNamespace, CNS_CONTROLLER, CNS_NAMESPACE, IDENTIFY_SIZE,
};
use crate::queue::Completion;
use crate::registers::{build_cc, ControllerRegs, Mmio};
use crate::NvmeError;
use alloc::vec::Vec;

/// How many times the driver polls for a completion before giving up.
pub const COMPLETION_POLL_BUDGET: usize = 10_000;
/// Admin queue size used by the driver (entries).
pub const ADMIN_QUEUE_SIZE: u16 = 64;
/// I/O queue size used by the driver (entries).
pub const IO_QUEUE_SIZE: u16 = 64;
/// I/O queue identifier used by the driver.
pub const IO_QUEUE_ID: u16 = 1;
/// Largest single transfer the driver issues: two 4 KiB pages.
/// Larger buffers are split into multiple commands.
pub const MAX_TRANSFER_BYTES: usize = 8192;

/// Translates a host buffer pointer into the physical address the
/// controller must DMA to/from.
pub trait Dma {
    fn phys(&self, ptr: *const u8) -> u64;
}

/// Identity mapping: the physical address is the pointer itself.
/// Correct for an identity-mapped kernel and for host tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdentityDma;

impl Dma for IdentityDma {
    fn phys(&self, ptr: *const u8) -> u64 {
        ptr as u64
    }
}

/// The command/completion transport underneath the driver.
///
/// A real implementation owns a `QueuePair` per queue, rings
/// doorbells, and waits for the controller to write completions.
/// `MockBackend` (below) completes commands synchronously.
pub trait NvmeBackend {
    /// Submit a 64-byte command. `admin` selects the admin queue.
    /// Returns the command identifier.
    fn submit(&mut self, admin: bool, cmd: &[u8; 64]) -> Result<u16, NvmeError>;
    /// Poll for the next completion on a queue, if one is ready.
    fn poll_completion(&mut self, admin: bool) -> Option<Completion>;
    /// Wait until CSTS.RDY matches `ready` (real backend polls the
    /// register; the mock returns immediately).
    fn wait_ready(&mut self, ready: bool) -> Result<(), NvmeError>;
}

/// What the driver learned about the (first) namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceInfo {
    /// Namespace identifier (1 for the first namespace).
    pub nsid: u32,
    /// Logical block size in bytes (512 or 4096).
    pub block_size: u64,
    /// Number of logical blocks in the namespace.
    pub block_count: u64,
    /// Controller model string (from Identify Controller).
    pub model: alloc::string::String,
    /// Controller serial number (from Identify Controller).
    pub serial: alloc::string::String,
}

/// The NVMe driver.
pub struct NvmeDriver<M: Mmio, B: NvmeBackend, D: Dma> {
    regs: ControllerRegs<M>,
    backend: B,
    dma: D,
    next_cid: u16,
    identify_buf: [u8; IDENTIFY_SIZE],
    /// Physical addresses of the admin queue memory (kept alive by
    /// the driver so the controller never DMAs into freed memory).
    admin_sq: Vec<[u8; 64]>,
    admin_cq: Vec<[u8; 16]>,
    io_sq: Vec<[u8; 64]>,
    io_cq: Vec<[u8; 16]>,
    namespace: Option<NamespaceInfo>,
}

impl<M: Mmio, B: NvmeBackend, D: Dma> NvmeDriver<M, B, D> {
    pub fn new(mmio: M, backend: B, dma: D) -> Self {
        Self {
            regs: ControllerRegs::new(mmio),
            backend,
            dma,
            next_cid: 1,
            identify_buf: [0u8; IDENTIFY_SIZE],
            admin_sq: alloc::vec![[0u8; 64]; ADMIN_QUEUE_SIZE as usize],
            admin_cq: alloc::vec![[0u8; 16]; ADMIN_QUEUE_SIZE as usize],
            io_sq: alloc::vec![[0u8; 64]; IO_QUEUE_SIZE as usize],
            io_cq: alloc::vec![[0u8; 16]; IO_QUEUE_SIZE as usize],
            namespace: None,
        }
    }

    /// The discovered namespace, if `init` has run.
    pub fn namespace(&self) -> Option<&NamespaceInfo> {
        self.namespace.as_ref()
    }

    fn next_cid(&mut self) -> u16 {
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1);
        if self.next_cid == 0 {
            self.next_cid = 1;
        }
        cid
    }

    fn wait_completion(&mut self, admin: bool, cid: u16) -> Result<Completion, NvmeError> {
        for _ in 0..COMPLETION_POLL_BUDGET {
            if let Some(c) = self.backend.poll_completion(admin) {
                if c.cid == cid {
                    return Ok(c);
                }
                // A completion for another command: drop it. (A real
                // driver would queue it; this driver only ever has
                // one command outstanding per queue.)
            }
        }
        Err(NvmeError::Timeout)
    }

    fn run_command(&mut self, admin: bool, cmd: [u8; 64]) -> Result<Completion, NvmeError> {
        let cid = u16::from_le_bytes(cmd[2..4].try_into().unwrap());
        self.backend.submit(admin, &cmd)?;
        let c = self.wait_completion(admin, cid)?;
        if !c.is_success() {
            return Err(NvmeError::CommandFailed { sc: c.status_code, sct: c.status_type });
        }
        Ok(c)
    }

    /// Run the full init sequence. On success the first namespace is
    /// discovered and block I/O is available.
    pub fn init(&mut self) -> Result<(), NvmeError> {
        // 1. Disable the controller and wait for RDY = 0.
        self.regs.set_controller_config(0);
        self.backend.wait_ready(false)?;
        // 2. Admin queues.
        self.regs.set_admin_queue_attrs(ADMIN_QUEUE_SIZE, ADMIN_QUEUE_SIZE);
        let asq = self.dma.phys(self.admin_sq.as_ptr() as *const u8);
        let acq = self.dma.phys(self.admin_cq.as_ptr() as *const u8);
        self.regs.set_admin_sq_addr(asq);
        self.regs.set_admin_cq_addr(acq);
        // 3. Enable, wait for RDY = 1.
        self.regs.set_controller_config(build_cc(true, 6, 4));
        self.backend.wait_ready(true)?;
        // 4. Identify Controller.
        let cid = self.next_cid();
        let prp = self.dma.phys(self.identify_buf.as_ptr());
        let cmd = identify(CNS_CONTROLLER, 0, cid, prp);
        self.run_command(true, cmd)?;
        let ctrl = IdentifyController::parse(&self.identify_buf)?;
        // 5. Create I/O queues.
        let cid = self.next_cid();
        let cq_prp = self.dma.phys(self.io_cq.as_ptr() as *const u8);
        let cmd = create_io_cq(IO_QUEUE_ID, IO_QUEUE_SIZE, cq_prp, 0, false, cid);
        self.run_command(true, cmd)?;
        let cid = self.next_cid();
        let sq_prp = self.dma.phys(self.io_sq.as_ptr() as *const u8);
        let cmd = create_io_sq(IO_QUEUE_ID, IO_QUEUE_SIZE, sq_prp, IO_QUEUE_ID, cid);
        self.run_command(true, cmd)?;
        // 6. Identify Namespace 1.
        let cid = self.next_cid();
        let prp = self.dma.phys(self.identify_buf.as_ptr());
        let cmd = identify(CNS_NAMESPACE, 1, cid, prp);
        self.run_command(true, cmd)?;
        let ns = IdentifyNamespace::parse(&self.identify_buf)?;
        let block_size = ns.block_size() as u64;
        if block_size == 0 || ns.size == 0 {
            return Err(NvmeError::NoNamespace);
        }
        self.namespace = Some(NamespaceInfo {
            nsid: 1,
            block_size,
            block_count: ns.size,
            model: ctrl.model_str(),
            serial: ctrl.serial_str(),
        });
        Ok(())
    }

    fn io_transfer(&mut self, write: bool, lba: u64, buf: &[u8]) -> Result<(), NvmeError> {
        let info = self.namespace.clone().ok_or(NvmeError::InvalidState)?;
        if buf.len() as u64 % info.block_size != 0 {
            return Err(NvmeError::InvalidArgument);
        }
        let mut offset = 0usize;
        let mut cur_lba = lba;
        while offset < buf.len() {
            let chunk = (buf.len() - offset).min(MAX_TRANSFER_BYTES);
            let num_blocks = (chunk as u64 / info.block_size) as u16;
            let prp1 = self.dma.phys(buf[offset..].as_ptr());
            let prp2 = if chunk > 4096 { self.dma.phys(buf[offset + 4096..].as_ptr()) } else { 0 };
            let cid = self.next_cid();
            let cmd = if write {
                io_write(info.nsid, cur_lba, num_blocks, prp1, prp2, cid)
            } else {
                io_read(info.nsid, cur_lba, num_blocks, prp1, prp2, cid)
            };
            self.run_command(false, cmd)?;
            offset += chunk;
            cur_lba += num_blocks as u64;
        }
        Ok(())
    }
}

impl<M: Mmio, B: NvmeBackend, D: Dma> BlockDevice for NvmeDriver<M, B, D> {
    fn block_size(&self) -> u64 {
        self.namespace.as_ref().map(|n| n.block_size).unwrap_or(0)
    }

    fn block_count(&self) -> u64 {
        self.namespace.as_ref().map(|n| n.block_count).unwrap_or(0)
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), NvmeError> {
        self.io_transfer(false, lba, buf)
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), NvmeError> {
        self.io_transfer(true, lba, buf)
    }

    fn flush(&mut self) -> Result<(), NvmeError> {
        let info = self.namespace.clone().ok_or(NvmeError::InvalidState)?;
        let cid = self.next_cid();
        let cmd = flush_cmd(info.nsid, cid);
        self.run_command(false, cmd)?;
        Ok(())
    }
}

/// Mock backend for host tests: completes commands synchronously and
/// performs the data transfer itself, treating PRP addresses as host
/// pointers.
///
/// SAFETY: the mock only ever dereferences PRP addresses that the
/// driver produced from real host buffers via `IdentityDma`, so the
/// pointers are valid for the transfer length. This is test-only
/// code; a real backend never dereferences PRP addresses.
pub struct MockBackend {
    identify_controller: [u8; IDENTIFY_SIZE],
    identify_namespace: [u8; IDENTIFY_SIZE],
    disk: Vec<u8>,
    block_size: u64,
    submitted: Vec<(bool, [u8; 64])>,
    pending: Vec<(bool, Completion)>,
    ready: bool,
}

impl MockBackend {
    /// A fake 1 MiB disk: `blocks` 512-byte blocks, serial/model as
    /// given in the canned Identify data.
    pub fn new(blocks: u64, block_size: u64) -> Self {
        Self {
            identify_controller: crate::commands::make_identify_controller_bytes(
                "SN-MOCK-0001",
                "Mock NVMe Ctrl",
            ),
            identify_namespace: crate::commands::make_identify_namespace_bytes(blocks, block_size as u32),
            disk: alloc::vec![0u8; (blocks * block_size) as usize],
            block_size,
            submitted: Vec::new(),
            pending: Vec::new(),
            ready: false,
        }
    }

    /// Commands submitted so far (admin flag + raw 64-byte command).
    pub fn submitted(&self) -> &[(bool, [u8; 64])] {
        &self.submitted
    }

    /// The fake disk contents, for test assertions.
    pub fn disk(&self) -> &[u8] {
        &self.disk
    }

    fn complete(&mut self, admin: bool, cid: u16, sc: u8, sct: u8) {
        self.pending.push((
            admin,
            Completion {
                result: 0,
                sq_head: 0,
                sq_id: 0,
                cid,
                phase: true,
                status_code: sc,
                status_type: sct,
            },
        ));
    }

    fn prp(cmd: &[u8; 64], dword: usize) -> u64 {
        let off = dword * 4;
        u64::from_le_bytes(cmd[off..off + 8].try_into().unwrap())
    }

    fn cdw(cmd: &[u8; 64], dword: usize) -> u32 {
        let off = dword * 4;
        u32::from_le_bytes(cmd[off..off + 4].try_into().unwrap())
    }
}

impl NvmeBackend for MockBackend {
    fn submit(&mut self, admin: bool, cmd: &[u8; 64]) -> Result<u16, NvmeError> {
        let cid = u16::from_le_bytes(cmd[2..4].try_into().unwrap());
        let opcode = cmd[0];
        self.submitted.push((admin, *cmd));
        let (sc, sct) = match (admin, opcode) {
            (true, crate::commands::ADMIN_IDENTIFY) => {
                let cns = Self::cdw(cmd, 10) as u8;
                let prp1 = Self::prp(cmd, 6) as *mut u8;
                let src = if cns == CNS_CONTROLLER {
                    &self.identify_controller
                } else {
                    &self.identify_namespace
                };
                // SAFETY: prp1 is a host pointer to a 4 KiB buffer
                // supplied by the driver (see struct docs).
                unsafe {
                    core::ptr::copy_nonoverlapping(src.as_ptr(), prp1, IDENTIFY_SIZE);
                }
                (0, 0)
            }
            (true, crate::commands::ADMIN_CREATE_IO_CQ)
            | (true, crate::commands::ADMIN_CREATE_IO_SQ) => (0, 0),
            (false, crate::commands::IO_READ) => {
                let lba = Self::cdw(cmd, 10) as u64 | ((Self::cdw(cmd, 11) as u64) << 32);
                let nlb = (Self::cdw(cmd, 12) & 0xFFFF) as u64 + 1;
                let bytes = nlb * self.block_size;
                let start = lba * self.block_size;
                if start + bytes > self.disk.len() as u64 {
                    (0x80, 0) // LBA out of range
                } else {
                    let prp1 = Self::prp(cmd, 6) as *mut u8;
                    let prp2 = Self::prp(cmd, 8) as *mut u8;
                    // SAFETY: PRPs are host pointers to the caller's
                    // buffer (see struct docs).
                    unsafe {
                        let first = (bytes as usize).min(4096);
                        core::ptr::copy_nonoverlapping(
                            self.disk.as_ptr().add(start as usize),
                            prp1,
                            first,
                        );
                        if bytes as usize > 4096 {
                            core::ptr::copy_nonoverlapping(
                                self.disk.as_ptr().add(start as usize + 4096),
                                prp2,
                                bytes as usize - 4096,
                            );
                        }
                    }
                    (0, 0)
                }
            }
            (false, crate::commands::IO_WRITE) => {
                let lba = Self::cdw(cmd, 10) as u64 | ((Self::cdw(cmd, 11) as u64) << 32);
                let nlb = (Self::cdw(cmd, 12) & 0xFFFF) as u64 + 1;
                let bytes = nlb * self.block_size;
                let start = lba * self.block_size;
                if start + bytes > self.disk.len() as u64 {
                    (0x80, 0)
                } else {
                    let prp1 = Self::prp(cmd, 6) as *const u8;
                    let prp2 = Self::prp(cmd, 8) as *const u8;
                    unsafe {
                        let first = (bytes as usize).min(4096);
                        core::ptr::copy_nonoverlapping(
                            prp1,
                            self.disk.as_mut_ptr().add(start as usize),
                            first,
                        );
                        if bytes as usize > 4096 {
                            core::ptr::copy_nonoverlapping(
                                prp2,
                                self.disk.as_mut_ptr().add(start as usize + 4096),
                                bytes as usize - 4096,
                            );
                        }
                    }
                    (0, 0)
                }
            }
            (false, crate::commands::IO_FLUSH) => (0, 0),
            _ => (crate::commands::SC_INVALID_OPCODE, 0),
        };
        self.complete(admin, cid, sc, sct);
        Ok(cid)
    }

    fn poll_completion(&mut self, admin: bool) -> Option<Completion> {
        let pos = self.pending.iter().position(|(a, _)| *a == admin)?;
        Some(self.pending.remove(pos).1)
    }

    fn wait_ready(&mut self, ready: bool) -> Result<(), NvmeError> {
        self.ready = ready;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registers::MockMmio;

    fn driver() -> NvmeDriver<MockMmio, MockBackend, IdentityDma> {
        NvmeDriver::new(MockMmio::new(0x2000), MockBackend::new(2048, 512), IdentityDma)
    }

    #[test]
    fn init_discovers_namespace() {
        let mut d = driver();
        assert!(d.namespace().is_none());
        d.init().unwrap();
        let ns = d.namespace().unwrap();
        assert_eq!(ns.nsid, 1);
        assert_eq!(ns.block_size, 512);
        assert_eq!(ns.block_count, 2048);
        assert_eq!(ns.model, "Mock NVMe Ctrl");
        assert_eq!(ns.serial, "SN-MOCK-0001");
        assert_eq!(d.block_size(), 512);
        assert_eq!(d.block_count(), 2048);
        // Init submitted the expected admin commands in order.
        let ops: Vec<u8> = d
            .backend
            .submitted()
            .iter()
            .filter(|(admin, _)| *admin)
            .map(|(_, cmd)| cmd[0])
            .collect();
        assert_eq!(
            ops,
            vec![
                crate::commands::ADMIN_IDENTIFY,
                crate::commands::ADMIN_CREATE_IO_CQ,
                crate::commands::ADMIN_CREATE_IO_SQ,
                crate::commands::ADMIN_IDENTIFY,
            ]
        );
    }

    #[test]
    fn read_write_roundtrip_via_block_device() {
        let mut d = driver();
        d.init().unwrap();
        let mut buf = [0x5Au8; 1024];
        d.write_blocks(100, &buf).unwrap();
        buf.fill(0);
        d.read_blocks(100, &mut buf).unwrap();
        assert!(buf.iter().all(|b| *b == 0x5A));
        assert_eq!(d.flush(), Ok(()));
    }

    #[test]
    fn multi_page_transfer_splits_into_chunks() {
        let mut d = driver();
        d.init().unwrap();
        // 16 KiB = two 8 KiB commands.
        let mut buf = alloc::vec![0x33u8; 16 * 1024];
        d.write_blocks(0, &buf).unwrap();
        buf.fill(0);
        d.read_blocks(0, &mut buf).unwrap();
        assert!(buf.iter().all(|b| *b == 0x33));
    }

    #[test]
    fn out_of_range_read_fails() {
        let mut d = driver();
        d.init().unwrap();
        let mut buf = [0u8; 512];
        assert_eq!(
            d.read_blocks(2048, &mut buf),
            Err(NvmeError::CommandFailed { sc: 0x80, sct: 0 })
        );
    }

    #[test]
    fn io_before_init_is_an_error() {
        let mut d = driver();
        let mut buf = [0u8; 512];
        assert_eq!(d.read_blocks(0, &mut buf), Err(NvmeError::InvalidState));
        assert_eq!(d.flush(), Err(NvmeError::InvalidState));
    }

    #[test]
    fn bad_buffer_size_is_rejected() {
        let mut d = driver();
        d.init().unwrap();
        let mut buf = [0u8; 100];
        assert_eq!(d.read_blocks(0, &mut buf), Err(NvmeError::InvalidArgument));
    }

    #[test]
    fn unknown_opcode_completes_with_error() {
        let mut backend = MockBackend::new(16, 512);
        let cmd = crate::commands::command(0xFF, 0, 1);
        backend.submit(true, &cmd).unwrap();
        let c = backend.poll_completion(true).unwrap();
        assert_eq!(c.status_code, crate::commands::SC_INVALID_OPCODE);
        assert!(!c.is_success());
    }
}
