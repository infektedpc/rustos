//! USB Mass Storage — Bulk-Only Transport (BOT) + SCSI.
//!
//! A BOT device has one bulk-OUT and one bulk-IN endpoint. Every
//! command is a 31-byte Command Block Wrapper (CBW), the data stage
//! moves `transfer_length` bytes, and the command ends with a 13-byte
//! Command Status Wrapper (CSW):
//!
//! ```text
//!   CBW:  "USBC" dCBWSignature (0x43425355), tag, transfer length,
//!         flags (bit 7 = data-IN), LUN, CDB length, 16-byte CDB
//!   CSW:  "USBS" dCSWSignature (0x53425355), tag, data residue, status
//!         (0 = passed, 1 = failed, 2 = phase error)
//! ```
//!
//! SCSI commands used here: TEST UNIT READY (0x00), INQUIRY (0x12),
//! READ CAPACITY (0x25), READ(10) (0x28), WRITE(10) (0x2A).

use crate::UsbError;
use alloc::vec::Vec;

/// CBW signature "USBC" (little-endian 0x43425355).
pub const CBW_SIGNATURE: u32 = 0x4342_5355;
/// CSW signature "USBS" (little-endian 0x5342_5355).
pub const CSW_SIGNATURE: u32 = 0x5342_5355;
pub const CBW_LEN: usize = 31;
pub const CSW_LEN: usize = 13;

/// SCSI operation codes.
pub mod scsi {
    pub const TEST_UNIT_READY: u8 = 0x00;
    pub const INQUIRY: u8 = 0x12;
    pub const READ_CAPACITY: u8 = 0x25;
    pub const READ_10: u8 = 0x28;
    pub const WRITE_10: u8 = 0x2A;
}

/// CSW status values.
pub mod csw_status {
    pub const PASSED: u8 = 0;
    pub const FAILED: u8 = 1;
    pub const PHASE_ERROR: u8 = 2;
}

/// A 31-byte Command Block Wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cbw {
    pub tag: u32,
    pub transfer_length: u32,
    /// True when the data stage is device-to-host (IN).
    pub data_in: bool,
    pub lun: u8,
    /// The SCSI command descriptor block (up to 16 bytes).
    pub cdb: [u8; 16],
    pub cdb_len: u8,
}

impl Cbw {
    pub fn new(tag: u32, transfer_length: u32, data_in: bool, cdb: &[u8]) -> Self {
        let mut full = [0u8; 16];
        let n = cdb.len().min(16);
        full[..n].copy_from_slice(&cdb[..n]);
        Self { tag, transfer_length, data_in, lun: 0, cdb: full, cdb_len: n as u8 }
    }

    pub fn to_bytes(&self) -> [u8; CBW_LEN] {
        let mut b = [0u8; CBW_LEN];
        b[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        b[4..8].copy_from_slice(&self.tag.to_le_bytes());
        b[8..12].copy_from_slice(&self.transfer_length.to_le_bytes());
        b[12] = if self.data_in { 0x80 } else { 0x00 };
        b[13] = self.lun;
        b[14] = self.cdb_len;
        b[15..31].copy_from_slice(&self.cdb);
        b
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < CBW_LEN {
            return Err(UsbError::TooShort);
        }
        if u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != CBW_SIGNATURE {
            return Err(UsbError::BadDescriptor);
        }
        let mut cdb = [0u8; 16];
        cdb.copy_from_slice(&bytes[15..31]);
        Ok(Self {
            tag: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            transfer_length: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            data_in: bytes[12] & 0x80 != 0,
            lun: bytes[13],
            cdb,
            cdb_len: bytes[14],
        })
    }
}

/// A 13-byte Command Status Wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Csw {
    pub tag: u32,
    pub data_residue: u32,
    pub status: u8,
}

impl Csw {
    pub fn parse(bytes: &[u8]) -> Result<Self, UsbError> {
        if bytes.len() < CSW_LEN {
            return Err(UsbError::TooShort);
        }
        if u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != CSW_SIGNATURE {
            return Err(UsbError::BadDescriptor);
        }
        Ok(Self {
            tag: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            data_residue: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            status: bytes[12],
        })
    }

    pub fn to_bytes(&self) -> [u8; CSW_LEN] {
        let mut b = [0u8; CSW_LEN];
        b[0..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
        b[4..8].copy_from_slice(&self.tag.to_le_bytes());
        b[8..12].copy_from_slice(&self.data_residue.to_le_bytes());
        b[12] = self.status;
        b
    }

    pub fn passed(&self) -> bool {
        self.status == csw_status::PASSED
    }
}

/// Build a 10-byte READ(10) CDB for `lba`, `block_count` blocks.
pub fn read10_cdb(lba: u32, block_count: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = scsi::READ_10;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&block_count.to_be_bytes());
    cdb
}

/// Build a 10-byte WRITE(10) CDB for `lba`, `block_count` blocks.
pub fn write10_cdb(lba: u32, block_count: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = scsi::WRITE_10;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&block_count.to_be_bytes());
    cdb
}

/// Build a 6-byte INQUIRY CDB, `alloc_len` bytes of response expected.
pub fn inquiry_cdb(alloc_len: u8) -> [u8; 6] {
    [scsi::INQUIRY, 0, 0, 0, alloc_len, 0]
}

/// Build a 10-byte READ CAPACITY CDB.
pub fn read_capacity_cdb() -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = scsi::READ_CAPACITY;
    cdb
}

/// Anything that can move bulk data to/from a BOT device.
pub trait BulkTransport {
    /// Send `data` on the bulk-OUT endpoint.
    fn bulk_out(&mut self, data: &[u8]) -> Result<(), UsbError>;
    /// Receive up to `out.len()` bytes on the bulk-IN endpoint.
    fn bulk_in(&mut self, out: &mut [u8]) -> Result<usize, UsbError>;
}

/// Block-device view of a USB mass-storage device (512-byte sectors).
pub trait BlockDevice {
    fn block_size(&self) -> usize;
    fn block_count(&self) -> u64;
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), UsbError>;
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), UsbError>;
}

/// A USB mass-storage device, generic over its bulk transport.
pub struct MassStorageDevice<T: BulkTransport> {
    transport: T,
    next_tag: u32,
    pub block_size: usize,
    /// Last block address, once READ CAPACITY has been run (None = unknown).
    pub last_lba: Option<u64>,
}

impl<T: BulkTransport> MassStorageDevice<T> {
    pub fn new(transport: T) -> Self {
        Self { transport, next_tag: 1, block_size: 512, last_lba: None }
    }

    fn next_tag(&mut self) -> u32 {
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1);
        tag
    }

    /// Run one command: send CBW, move the data stage, read the CSW.
    /// `data_out` is sent for writes; `data_in` is filled for reads.
    /// Returns the CSW; callers check `passed()`.
    pub fn command(
        &mut self,
        cdb: &[u8],
        data_out: Option<&[u8]>,
        data_in: Option<&mut [u8]>,
    ) -> Result<Csw, UsbError> {
        let (len, is_in) = match (&data_out, &data_in) {
            (Some(d), None) => (d.len() as u32, false),
            (None, Some(d)) => (d.len() as u32, true),
            (None, None) => (0, false),
            (Some(_), Some(_)) => return Err(UsbError::InvalidState),
        };
        let tag = self.next_tag();
        let cbw = Cbw::new(tag, len, is_in, cdb);
        self.transport.bulk_out(&cbw.to_bytes())?;
        if let Some(d) = data_out {
            self.transport.bulk_out(d)?;
        }
        if let Some(d) = data_in {
            let mut filled = 0;
            while filled < d.len() {
                let n = self.transport.bulk_in(&mut d[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled != d.len() {
                return Err(UsbError::TransferFailed);
            }
        }
        let mut csw_bytes = [0u8; CSW_LEN];
        let n = self.transport.bulk_in(&mut csw_bytes)?;
        if n < CSW_LEN {
            return Err(UsbError::TransferFailed);
        }
        let csw = Csw::parse(&csw_bytes)?;
        if csw.tag != tag {
            return Err(UsbError::BadDescriptor);
        }
        Ok(csw)
    }

    /// TEST UNIT READY — true when the device is ready.
    pub fn test_unit_ready(&mut self) -> Result<bool, UsbError> {
        let csw = self.command(&[scsi::TEST_UNIT_READY], None, None)?;
        Ok(csw.passed())
    }

    /// INQUIRY — returns the 36-byte standard inquiry data.
    pub fn inquiry(&mut self) -> Result<[u8; 36], UsbError> {
        let mut buf = [0u8; 36];
        let csw = self.command(&inquiry_cdb(36), None, Some(&mut buf))?;
        if !csw.passed() {
            return Err(UsbError::DeviceError(csw.status));
        }
        Ok(buf)
    }

    /// READ CAPACITY — returns (last LBA, block size in bytes).
    pub fn read_capacity(&mut self) -> Result<(u64, u32), UsbError> {
        let mut buf = [0u8; 8];
        let csw = self.command(&read_capacity_cdb(), None, Some(&mut buf))?;
        if !csw.passed() {
            return Err(UsbError::DeviceError(csw.status));
        }
        let last_lba = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as u64;
        let block_size = u32::from_be_bytes(buf[4..8].try_into().unwrap());
        self.last_lba = Some(last_lba);
        self.block_size = block_size as usize;
        Ok((last_lba, block_size))
    }
}

impl<T: BulkTransport> BlockDevice for MassStorageDevice<T> {
    fn block_size(&self) -> usize {
        self.block_size
    }
    fn block_count(&self) -> u64 {
        self.last_lba.map(|l| l + 1).unwrap_or(0)
    }
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), UsbError> {
        if buf.len() % self.block_size != 0 {
            return Err(UsbError::InvalidState);
        }
        let count = (buf.len() / self.block_size) as u16;
        let cdb = read10_cdb(lba as u32, count);
        let csw = self.command(&cdb, None, Some(buf))?;
        if !csw.passed() {
            return Err(UsbError::DeviceError(csw.status));
        }
        Ok(())
    }
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), UsbError> {
        if buf.len() % self.block_size != 0 {
            return Err(UsbError::InvalidState);
        }
        let count = (buf.len() / self.block_size) as u16;
        let cdb = write10_cdb(lba as u32, count);
        let csw = self.command(&cdb, Some(buf), None)?;
        if !csw.passed() {
            return Err(UsbError::DeviceError(csw.status));
        }
        Ok(())
    }
}

/// In-memory fake bulk transport for host tests: records CBWs, serves
/// canned IN data, and stores OUT data (the "disk" contents).
pub struct MockBulk {
    pub cbws: Vec<Cbw>,
    /// Bytes the device will return on bulk-IN (data stage, then CSW).
    pub in_data: Vec<u8>,
    /// Bytes received on bulk-OUT (CBWs stripped out by the test helper).
    pub out_data: Vec<u8>,
    /// CSW to return after the data stage.
    pub csw: Csw,
}

impl MockBulk {
    pub fn new() -> Self {
        Self {
            cbws: Vec::new(),
            in_data: Vec::new(),
            out_data: Vec::new(),
            csw: Csw { tag: 0, data_residue: 0, status: csw_status::PASSED },
        }
    }

    /// Queue `data` as the next bulk-IN payload, followed by a passing
    /// CSW with the given tag.
    pub fn queue_read(&mut self, tag: u32, data: &[u8]) {
        self.in_data.extend_from_slice(data);
        self.csw = Csw { tag, data_residue: 0, status: csw_status::PASSED };
    }

    /// Queue a passing CSW only (no data stage).
    pub fn queue_csw(&mut self, tag: u32) {
        self.csw = Csw { tag, data_residue: 0, status: csw_status::PASSED };
    }
}

impl Default for MockBulk {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkTransport for MockBulk {
    fn bulk_out(&mut self, data: &[u8]) -> Result<(), UsbError> {
        if data.len() == CBW_LEN {
            if let Ok(cbw) = Cbw::from_bytes(data) {
                self.cbws.push(cbw);
                return Ok(());
            }
        }
        self.out_data.extend_from_slice(data);
        Ok(())
    }

    fn bulk_in(&mut self, out: &mut [u8]) -> Result<usize, UsbError> {
        if !self.in_data.is_empty() {
            let n = out.len().min(self.in_data.len());
            out[..n].copy_from_slice(&self.in_data[..n]);
            self.in_data.drain(..n);
            return Ok(n);
        }
        // No data left: return the CSW.
        let bytes = self.csw.to_bytes();
        let n = out.len().min(CSW_LEN);
        out[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbw_round_trip() {
        let cbw = Cbw::new(0x42, 512, true, &read10_cdb(100, 1));
        let back = Cbw::from_bytes(&cbw.to_bytes()).unwrap();
        assert_eq!(back, cbw);
        assert_eq!(back.tag, 0x42);
        assert!(back.data_in);
        assert_eq!(back.cdb[0], scsi::READ_10);
    }

    #[test]
    fn cbw_rejects_bad_signature_and_short() {
        let mut b = Cbw::new(1, 0, false, &[scsi::TEST_UNIT_READY]).to_bytes();
        b[0] = 0;
        assert_eq!(Cbw::from_bytes(&b), Err(UsbError::BadDescriptor));
        assert_eq!(Cbw::from_bytes(&[0u8; 10]), Err(UsbError::TooShort));
    }

    #[test]
    fn csw_round_trip_and_passed() {
        let csw = Csw { tag: 7, data_residue: 0, status: csw_status::PASSED };
        let back = Csw::parse(&csw.to_bytes()).unwrap();
        assert_eq!(back, csw);
        assert!(back.passed());
        let failed = Csw { tag: 7, data_residue: 0, status: csw_status::FAILED };
        assert!(!failed.passed());
        assert_eq!(Csw::parse(&[0u8; 5]), Err(UsbError::TooShort));
    }

    #[test]
    fn scsi_cdb_layout() {
        let cdb = read10_cdb(0x0001_0203, 4);
        assert_eq!(cdb[0], scsi::READ_10);
        assert_eq!(&cdb[2..6], &[0x00, 0x01, 0x02, 0x03]);
        assert_eq!(&cdb[7..9], &[0x00, 0x04]);
        let cdb = write10_cdb(0x10, 2);
        assert_eq!(cdb[0], scsi::WRITE_10);
        let cdb = inquiry_cdb(36);
        assert_eq!(cdb, [0x12, 0, 0, 0, 36, 0]);
    }

    #[test]
    fn read_blocks_via_mock() {
        let mut mock = MockBulk::new();
        // Tag 1 is the first command's tag.
        let mut data = vec![0u8; 512];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        mock.queue_read(1, &data);
        let mut dev = MassStorageDevice::new(mock);
        let mut buf = [0u8; 512];
        dev.read_blocks(0, &mut buf).unwrap();
        assert_eq!(buf, data.as_slice());
        // The CBW asked for READ(10) with 1 block.
        assert_eq!(dev.transport.cbws.len(), 1);
        assert_eq!(dev.transport.cbws[0].cdb[0], scsi::READ_10);
    }

    #[test]
    fn write_blocks_via_mock() {
        let mut mock = MockBulk::new();
        mock.queue_csw(1);
        let mut dev = MassStorageDevice::new(mock);
        let data = [0xAAu8; 512];
        dev.write_blocks(5, &data).unwrap();
        assert_eq!(dev.transport.cbws[0].cdb[0], scsi::WRITE_10);
        // WRITE(10) LBA 5.
        assert_eq!(&dev.transport.cbws[0].cdb[2..6], &[0, 0, 0, 5]);
        assert_eq!(dev.transport.out_data, data);
    }

    #[test]
    fn read_capacity_parses_big_endian() {
        let mut mock = MockBulk::new();
        // Last LBA 0x0000_03FF (1023), block size 512.
        let mut resp = [0u8; 8];
        resp[0..4].copy_from_slice(&1023u32.to_be_bytes());
        resp[4..8].copy_from_slice(&512u32.to_be_bytes());
        mock.queue_read(1, &resp);
        let mut dev = MassStorageDevice::new(mock);
        let (last, size) = dev.read_capacity().unwrap();
        assert_eq!((last, size), (1023, 512));
        assert_eq!(dev.block_count(), 1024);
    }

    #[test]
    fn test_unit_ready_and_failed_csw() {
        let mut mock = MockBulk::new();
        mock.queue_csw(1);
        let mut dev = MassStorageDevice::new(mock);
        assert!(dev.test_unit_ready().unwrap());
        // A failing CSW on inquiry becomes a DeviceError.
        let mut mock = MockBulk::new();
        mock.csw = Csw { tag: 1, data_residue: 0, status: csw_status::FAILED };
        let mut dev = MassStorageDevice::new(mock);
        assert_eq!(dev.inquiry(), Err(UsbError::DeviceError(csw_status::FAILED)));
    }

    #[test]
    fn unaligned_block_buffer_rejected() {
        let mock = MockBulk::new();
        let mut dev = MassStorageDevice::new(mock);
        let mut buf = [0u8; 100];
        assert_eq!(dev.read_blocks(0, &mut buf), Err(UsbError::InvalidState));
    }
}
