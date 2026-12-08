//! NVMe admin and I/O commands (NVMe base spec 1.4, ch. 5–7) and
//! Identify data parsing.
//!
//! A command is one 64-byte submission-queue entry:
//!
//! ```text
//! DW0  opcode (byte 0) | fused (byte 1) | CID (bytes 2..4)
//! DW1  namespace ID
//! DW2  CDW2      DW3  CDW3
//! DW4  metadata pointer (low)   DW5  metadata pointer (high)
//! DW6  PRP entry 1 (low)        DW7  PRP entry 1 (high)
//! DW8  PRP entry 2 (low)        DW9  PRP entry 2 (high)
//! DW10..DW15  CDW10..CDW15 (command-specific)
//! ```

use crate::NvmeError;
use alloc::string::String;

/// Admin opcodes.
pub const ADMIN_DELETE_IO_SQ: u8 = 0x00;
pub const ADMIN_CREATE_IO_SQ: u8 = 0x01;
pub const ADMIN_GET_LOG_PAGE: u8 = 0x02;
pub const ADMIN_DELETE_IO_CQ: u8 = 0x04;
pub const ADMIN_CREATE_IO_CQ: u8 = 0x05;
pub const ADMIN_IDENTIFY: u8 = 0x06;
pub const ADMIN_ABORT: u8 = 0x08;
pub const ADMIN_SET_FEATURES: u8 = 0x09;
pub const ADMIN_GET_FEATURES: u8 = 0x0A;
pub const ADMIN_ASYNC_EVENT: u8 = 0x0C;
pub const ADMIN_FIRMWARE_COMMIT: u8 = 0x10;
pub const ADMIN_FIRMWARE_DOWNLOAD: u8 = 0x11;
pub const ADMIN_FORMAT_NVM: u8 = 0x80;

/// NVM I/O opcodes.
pub const IO_FLUSH: u8 = 0x00;
pub const IO_WRITE: u8 = 0x01;
pub const IO_READ: u8 = 0x02;
pub const IO_WRITE_UNCORRECTABLE: u8 = 0x04;
pub const IO_COMPARE: u8 = 0x05;
pub const IO_WRITE_ZEROES: u8 = 0x08;
pub const IO_DATASET_MANAGEMENT: u8 = 0x09;

/// Identify CNS values: 0 = namespace, 1 = controller,
/// 2 = active namespace ID list.
pub const CNS_NAMESPACE: u8 = 0;
pub const CNS_CONTROLLER: u8 = 1;
pub const CNS_ACTIVE_NAMESPACES: u8 = 2;

/// Generic status codes (status-code type 0).
pub const SC_SUCCESS: u8 = 0x00;
pub const SC_INVALID_OPCODE: u8 = 0x01;
pub const SC_INVALID_FIELD: u8 = 0x02;
pub const SC_DATA_TRANSFER_ERROR: u8 = 0x04;
pub const SC_INTERNAL_ERROR: u8 = 0x06;
pub const SC_LBA_OUT_OF_RANGE: u8 = 0x80;

/// Size of an Identify data structure (one 4 KiB page).
pub const IDENTIFY_SIZE: usize = 4096;

fn set_u32(cmd: &mut [u8; 64], dword: usize, value: u32) {
    let off = dword * 4;
    cmd[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn set_u64(cmd: &mut [u8; 64], dword: usize, value: u64) {
    let off = dword * 4;
    cmd[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

/// Start a command: opcode in DW0 byte 0, CID in DW0 bytes 2..4,
/// namespace ID in DW1.
pub fn command(opcode: u8, nsid: u32, cid: u16) -> [u8; 64] {
    let mut cmd = [0u8; 64];
    cmd[0] = opcode;
    cmd[2..4].copy_from_slice(&cid.to_le_bytes());
    set_u32(&mut cmd, 1, nsid);
    cmd
}

/// Identify command. `cns` selects controller (1) or namespace (0);
/// `prp1` is the physical address of the 4 KiB Identify buffer.
pub fn identify(cns: u8, nsid: u32, cid: u16, prp1: u64) -> [u8; 64] {
    let mut cmd = command(ADMIN_IDENTIFY, nsid, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u32(&mut cmd, 10, cns as u32);
    cmd
}

/// Create I/O Completion Queue. CDW10 = (queue size - 1) | (qid << 16),
/// CDW11 = interrupt vector | (interrupts enabled << 1) |
/// (physically contiguous << 0).
pub fn create_io_cq(qid: u16, size: u16, prp1: u64, vector: u16, interrupts: bool, cid: u16) -> [u8; 64] {
    let mut cmd = command(ADMIN_CREATE_IO_CQ, 0, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u32(&mut cmd, 10, ((size.saturating_sub(1) as u32)) | ((qid as u32) << 16));
    let mut cdw11 = vector as u32;
    if interrupts {
        cdw11 |= 1 << 1;
    }
    cdw11 |= 1; // physically contiguous
    set_u32(&mut cmd, 11, cdw11);
    cmd
}

/// Create I/O Submission Queue. CDW10 = (queue size - 1) | (qid << 16),
/// CDW11 = CQ id | (physically contiguous << 0) | (priority << 1).
pub fn create_io_sq(qid: u16, size: u16, prp1: u64, cqid: u16, cid: u16) -> [u8; 64] {
    let mut cmd = command(ADMIN_CREATE_IO_SQ, 0, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u32(&mut cmd, 10, ((size.saturating_sub(1) as u32)) | ((qid as u32) << 16));
    set_u32(&mut cmd, 11, (cqid as u32) | 1);
    cmd
}

/// Delete an I/O queue (works for both CQ and SQ opcodes).
pub fn delete_io_queue(opcode: u8, qid: u16, cid: u16) -> [u8; 64] {
    let mut cmd = command(opcode, 0, cid);
    set_u32(&mut cmd, 10, qid as u32);
    cmd
}

/// NVM Read. CDW10/11 = starting LBA, CDW12 = number of logical
/// blocks - 1. `prp1`/`prp2` are the data buffer physical addresses
/// (PRP2 is the second page, or 0 for a single-page transfer).
pub fn io_read(nsid: u32, lba: u64, num_blocks: u16, prp1: u64, prp2: u64, cid: u16) -> [u8; 64] {
    let mut cmd = command(IO_READ, nsid, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u64(&mut cmd, 8, prp2);
    set_u32(&mut cmd, 10, (lba & 0xFFFF_FFFF) as u32);
    set_u32(&mut cmd, 11, (lba >> 32) as u32);
    set_u32(&mut cmd, 12, num_blocks.saturating_sub(1) as u32);
    cmd
}

/// NVM Write (same layout as Read).
pub fn io_write(nsid: u32, lba: u64, num_blocks: u16, prp1: u64, prp2: u64, cid: u16) -> [u8; 64] {
    let mut cmd = command(IO_WRITE, nsid, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u64(&mut cmd, 8, prp2);
    set_u32(&mut cmd, 10, (lba & 0xFFFF_FFFF) as u32);
    set_u32(&mut cmd, 11, (lba >> 32) as u32);
    set_u32(&mut cmd, 12, num_blocks.saturating_sub(1) as u32);
    cmd
}

/// NVM Flush: make all previously completed writes durable.
pub fn flush(nsid: u32, cid: u16) -> [u8; 64] {
    command(IO_FLUSH, nsid, cid)
}

/// Dataset Management (TRIM / deallocate). CDW10 = number of ranges - 1,
/// CDW11 = deallocate attribute (bit 2 = deallocate).
pub fn dataset_management(nsid: u32, num_ranges: u16, deallocate: bool, prp1: u64, cid: u16) -> [u8; 64] {
    let mut cmd = command(IO_DATASET_MANAGEMENT, nsid, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u32(&mut cmd, 10, num_ranges.saturating_sub(1) as u32);
    set_u32(&mut cmd, 11, if deallocate { 1 << 2 } else { 0 });
    cmd
}

/// Get Log Page. CDW10 = (number of dwords - 1) | (log page id << 16).
pub fn get_log_page(nsid: u32, log_page: u8, num_dwords: u16, prp1: u64, cid: u16) -> [u8; 64] {
    let mut cmd = command(ADMIN_GET_LOG_PAGE, nsid, cid);
    set_u64(&mut cmd, 6, prp1);
    set_u32(&mut cmd, 10, ((num_dwords.saturating_sub(1) as u32)) | ((log_page as u32) << 16));
    cmd
}

/// Trim trailing spaces and NULs from a fixed-width ASCII field, as
/// used by the Identify serial/model/firmware strings.
pub fn ascii_field(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b' ' || bytes[end - 1] == 0) {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Parsed Identify Controller data (4096 bytes, NVMe 1.4 fig. 249).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifyController {
    pub serial: [u8; 20],
    pub model: [u8; 40],
    pub firmware: [u8; 8],
    /// Version register value, e.g. 0x00010400 = spec 1.4.
    pub version: u32,
    /// Max data transfer size, as a power of two (0 = no limit
    /// reported; MDTS field, offset 77).
    pub max_data_transfer: u8,
    /// Optional admin command support (OACS, offset 256).
    pub optional_admin_commands: u16,
    /// Controller ID (CNTLID, offset 78).
    pub controller_id: u16,
}

impl IdentifyController {
    pub fn parse(data: &[u8]) -> Result<Self, NvmeError> {
        if data.len() < 512 {
            return Err(NvmeError::BadIdentify);
        }
        let mut serial = [0u8; 20];
        serial.copy_from_slice(&data[4..24]);
        let mut model = [0u8; 40];
        model.copy_from_slice(&data[24..64]);
        let mut firmware = [0u8; 8];
        firmware.copy_from_slice(&data[64..72]);
        Ok(Self {
            serial,
            model,
            firmware,
            version: u32::from_le_bytes(data[80..84].try_into().unwrap()),
            max_data_transfer: data[77],
            optional_admin_commands: u16::from_le_bytes(data[256..258].try_into().unwrap()),
            controller_id: u16::from_le_bytes(data[78..80].try_into().unwrap()),
        })
    }

    pub fn serial_str(&self) -> String {
        ascii_field(&self.serial)
    }
    pub fn model_str(&self) -> String {
        ascii_field(&self.model)
    }
    pub fn firmware_str(&self) -> String {
        ascii_field(&self.firmware)
    }
}

/// One LBA format from the Identify Namespace LBA Format array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LbaFormat {
    /// Metadata size in bytes (0 = no metadata).
    pub metadata_size: u16,
    /// Logical block data size in bytes (1 << lbads).
    pub data_size: u32,
    /// Relative performance (0 = best).
    pub relative_performance: u8,
}

/// Parsed Identify Namespace data (4096 bytes, NVMe 1.4 fig. 245).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifyNamespace {
    /// Namespace size, in logical blocks (NSZE, offset 0).
    pub size: u64,
    /// Namespace capacity, in logical blocks (NCAP, offset 8).
    pub capacity: u64,
    /// Namespace utilisation, in logical blocks (NUSE, offset 16).
    pub in_use: u64,
    /// Number of LBA formats (NLBAF, offset 25) + 1.
    pub lba_formats: [LbaFormat; 16],
    /// Formatted LBA size index (FLBAS low nibble, offset 26).
    pub current_format: usize,
}

impl IdentifyNamespace {
    pub fn parse(data: &[u8]) -> Result<Self, NvmeError> {
        if data.len() < 128 {
            return Err(NvmeError::BadIdentify);
        }
        let size = u64::from_le_bytes(data[0..8].try_into().unwrap());
        let capacity = u64::from_le_bytes(data[8..16].try_into().unwrap());
        let in_use = u64::from_le_bytes(data[16..24].try_into().unwrap());
        let mut lba_formats = [LbaFormat { metadata_size: 0, data_size: 0, relative_performance: 0 }; 16];
        for i in 0..16 {
            let off = 128 + i * 16;
            let metadata_size = u16::from_le_bytes(data[off..off + 2].try_into().unwrap());
            let lbads = data[off + 2];
            let relative_performance = data[off + 3];
            // A zero data size means "format not supported"; keep the
            // entry but mark it with data_size 0.
            let data_size = if lbads >= 31 { 0 } else { 1u32 << lbads };
            lba_formats[i] = LbaFormat { metadata_size, data_size, relative_performance };
        }
        Ok(Self {
            size,
            capacity,
            in_use,
            lba_formats,
            current_format: (data[26] & 0xF) as usize,
        })
    }

    /// The LBA format this namespace is currently formatted with.
    pub fn current_lba_format(&self) -> &LbaFormat {
        &self.lba_formats[self.current_format]
    }

    /// Logical block size in bytes for the current format.
    pub fn block_size(&self) -> u32 {
        self.current_lba_format().data_size
    }
}

/// Build a canned 4096-byte Identify Controller buffer for tests and
/// for the mock backend: serial `SN`, model `MODEL`, version 1.4.
pub fn make_identify_controller_bytes(serial: &str, model: &str) -> [u8; IDENTIFY_SIZE] {
    let mut data = [0u8; IDENTIFY_SIZE];
    let mut put = |off: usize, s: &str, width: usize| {
        let bytes = s.as_bytes();
        let n = bytes.len().min(width);
        data[off..off + n].copy_from_slice(&bytes[..n]);
        for b in &mut data[off + n..off + width] {
            *b = b' ';
        }
    };
    put(4, serial, 20);
    put(24, model, 40);
    put(64, "1.0", 8);
    data[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes());
    data[77] = 5; // MDTS: 2^5 pages max transfer
    data
}

/// Build a canned 4096-byte Identify Namespace buffer for tests and
/// for the mock backend: `blocks` logical blocks, LBA format 0 =
/// `block_size` bytes (lbads = log2(block_size)).
pub fn make_identify_namespace_bytes(blocks: u64, block_size: u32) -> [u8; IDENTIFY_SIZE] {
    let mut data = [0u8; IDENTIFY_SIZE];
    data[0..8].copy_from_slice(&blocks.to_le_bytes());
    data[8..16].copy_from_slice(&blocks.to_le_bytes());
    data[16..24].copy_from_slice(&0u64.to_le_bytes());
    data[25] = 0; // NLBAF = 0 (one format)
    data[26] = 0; // FLBAS = format 0
    let lbads = 31 - block_size.leading_zeros() as u8;
    let off = 128;
    data[off..off + 2].copy_from_slice(&0u16.to_le_bytes()); // metadata size
    data[off + 2] = lbads;
    data[off + 3] = 0; // best relative performance
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_layout_opcode_nsid_cid() {
        let cmd = command(IO_READ, 1, 0x1234);
        assert_eq!(cmd[0], IO_READ);
        assert_eq!(u16::from_le_bytes(cmd[2..4].try_into().unwrap()), 0x1234);
        assert_eq!(u32::from_le_bytes(cmd[4..8].try_into().unwrap()), 1);
    }

    #[test]
    fn identify_command_builds() {
        let cmd = identify(CNS_CONTROLLER, 0, 7, 0x2000_0000);
        assert_eq!(cmd[0], ADMIN_IDENTIFY);
        // PRP1 at DW6 (bytes 24..32).
        assert_eq!(u64::from_le_bytes(cmd[24..32].try_into().unwrap()), 0x2000_0000);
        // CDW10 (bytes 40..44) = CNS.
        assert_eq!(u32::from_le_bytes(cmd[40..44].try_into().unwrap()), 1);
    }

    #[test]
    fn create_io_queues_build() {
        let cq = create_io_cq(1, 64, 0x3000, 5, true, 3);
        assert_eq!(cq[0], ADMIN_CREATE_IO_CQ);
        assert_eq!(u32::from_le_bytes(cq[40..44].try_into().unwrap()), 63 | (1 << 16));
        // CDW11: vector 5 | IEN (bit 1) | PC (bit 0).
        assert_eq!(u32::from_le_bytes(cq[44..48].try_into().unwrap()), 5 | 0b11);
        let sq = create_io_sq(1, 64, 0x4000, 1, 4);
        assert_eq!(sq[0], ADMIN_CREATE_IO_SQ);
        assert_eq!(u32::from_le_bytes(sq[44..48].try_into().unwrap()), 1 | 1);
    }

    #[test]
    fn io_read_write_layout() {
        let lba = 0x1_0000_0042u64;
        let cmd = io_read(1, lba, 8, 0x5000, 0x6000, 9);
        assert_eq!(cmd[0], IO_READ);
        assert_eq!(u32::from_le_bytes(cmd[40..44].try_into().unwrap()), 0x42);
        assert_eq!(u32::from_le_bytes(cmd[44..48].try_into().unwrap()), 0x1);
        // CDW12 = num_blocks - 1.
        assert_eq!(u32::from_le_bytes(cmd[48..52].try_into().unwrap()), 7);
        assert_eq!(u64::from_le_bytes(cmd[24..32].try_into().unwrap()), 0x5000);
        assert_eq!(u64::from_le_bytes(cmd[32..40].try_into().unwrap()), 0x6000);
        let w = io_write(1, 0, 1, 0x5000, 0, 10);
        assert_eq!(w[0], IO_WRITE);
        assert_eq!(u32::from_le_bytes(w[48..52].try_into().unwrap()), 0);
        let f = flush(1, 11);
        assert_eq!(f[0], IO_FLUSH);
    }

    #[test]
    fn dataset_management_and_log_page() {
        let dsm = dataset_management(1, 3, true, 0x7000, 12);
        assert_eq!(dsm[0], IO_DATASET_MANAGEMENT);
        assert_eq!(u32::from_le_bytes(dsm[40..44].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(dsm[44..48].try_into().unwrap()), 1 << 2);
        let log = get_log_page(0, 1, 4, 0x8000, 13);
        assert_eq!(log[0], ADMIN_GET_LOG_PAGE);
        assert_eq!(u32::from_le_bytes(log[40..44].try_into().unwrap()), 3 | (1 << 16));
    }

    #[test]
    fn identify_controller_parsing() {
        let data = make_identify_controller_bytes("SN123456", "QEMU NVMe Ctrl");
        let id = IdentifyController::parse(&data).unwrap();
        assert_eq!(id.serial_str(), "SN123456");
        assert_eq!(id.model_str(), "QEMU NVMe Ctrl");
        assert_eq!(id.firmware_str(), "1.0");
        assert_eq!(id.version, 0x0001_0400);
        assert_eq!(id.max_data_transfer, 5);
        assert_eq!(IdentifyController::parse(&data[..100]), Err(NvmeError::BadIdentify));
    }

    #[test]
    fn identify_namespace_parsing() {
        let data = make_identify_namespace_bytes(1_000_000, 512);
        let ns = IdentifyNamespace::parse(&data).unwrap();
        assert_eq!(ns.size, 1_000_000);
        assert_eq!(ns.capacity, 1_000_000);
        assert_eq!(ns.block_size(), 512);
        assert_eq!(ns.current_lba_format().data_size, 512);
        let data4k = make_identify_namespace_bytes(100, 4096);
        assert_eq!(IdentifyNamespace::parse(&data4k).unwrap().block_size(), 4096);
        assert_eq!(IdentifyNamespace::parse(&data[..10]), Err(NvmeError::BadIdentify));
    }

    #[test]
    fn ascii_field_trims_spaces_and_nuls() {
        assert_eq!(ascii_field(b"ABC   "), "ABC");
        assert_eq!(ascii_field(b"ABC\0\0\0"), "ABC");
        assert_eq!(ascii_field(b""), "");
    }
}
