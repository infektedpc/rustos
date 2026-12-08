//! The `BlockDevice` trait: what a filesystem consumes, no matter
//! which storage device is underneath.
//!
//! This is the seam to `rustos-storage` (being built in parallel and
//! not present in this tree yet) and to `rustos-fs`: a block device
//! exposes its geometry (`block_size` / `block_count`) and block
//! reads/writes in whole blocks. The `NvmeDriver` implements this
//! trait; tests use `MockBlockDevice`, an in-memory disk.
//!
//! Contract:
//! * `read_blocks` / `write_blocks` buffers must be a whole number
//!   of blocks long; implementations return
//!   `NvmeError::InvalidArgument` otherwise.
//! * `lba + buf.len() / block_size` must not exceed `block_count`;
//!   out-of-range accesses return `NvmeError::CommandFailed` with
//!   status code `0x80` (LBA out of range) from a real driver, or
//!   `InvalidArgument` from the mock — callers must not rely on which.

use crate::NvmeError;
use alloc::vec::Vec;

/// A block-addressable storage device.
pub trait BlockDevice {
    /// Bytes per logical block (512 or 4096 for NVMe).
    fn block_size(&self) -> u64;
    /// Number of addressable logical blocks.
    fn block_count(&self) -> u64;
    /// Read `buf.len() / block_size` blocks starting at `lba` into `buf`.
    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), NvmeError>;
    /// Write `buf.len() / block_size` blocks starting at `lba` from `buf`.
    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), NvmeError>;
    /// Make all completed writes durable on the media.
    fn flush(&mut self) -> Result<(), NvmeError>;
}

/// In-memory fake disk for host tests: a byte array with a fixed
/// block size. Also useful as a reference implementation of the
/// `BlockDevice` contract for `rustos-storage` to test against.
pub struct MockBlockDevice {
    data: Vec<u8>,
    block_size: u64,
}

impl MockBlockDevice {
    pub fn new(block_size: u64, block_count: u64) -> Self {
        Self { data: alloc::vec![0u8; (block_size * block_count) as usize], block_size }
    }

    /// Fill the whole disk with a repeating byte (test helper).
    pub fn fill(&mut self, byte: u8) {
        self.data.fill(byte);
    }
}

impl BlockDevice for MockBlockDevice {
    fn block_size(&self) -> u64 {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.data.len() as u64 / self.block_size
    }

    fn read_blocks(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), NvmeError> {
        if buf.len() as u64 % self.block_size != 0 {
            return Err(NvmeError::InvalidArgument);
        }
        let start = lba.checked_mul(self.block_size).ok_or(NvmeError::InvalidArgument)?;
        let end = start.checked_add(buf.len() as u64).ok_or(NvmeError::InvalidArgument)?;
        if end > self.data.len() as u64 {
            return Err(NvmeError::InvalidArgument);
        }
        buf.copy_from_slice(&self.data[start as usize..end as usize]);
        Ok(())
    }

    fn write_blocks(&mut self, lba: u64, buf: &[u8]) -> Result<(), NvmeError> {
        if buf.len() as u64 % self.block_size != 0 {
            return Err(NvmeError::InvalidArgument);
        }
        let start = lba.checked_mul(self.block_size).ok_or(NvmeError::InvalidArgument)?;
        let end = start.checked_add(buf.len() as u64).ok_or(NvmeError::InvalidArgument)?;
        if end > self.data.len() as u64 {
            return Err(NvmeError::InvalidArgument);
        }
        self.data[start as usize..end as usize].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), NvmeError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_block_device_roundtrip() {
        let mut disk = MockBlockDevice::new(512, 100);
        assert_eq!(disk.block_size(), 512);
        assert_eq!(disk.block_count(), 100);
        let mut buf = [0xAAu8; 1024];
        disk.write_blocks(10, &buf).unwrap();
        buf.fill(0);
        disk.read_blocks(10, &mut buf).unwrap();
        assert!(buf.iter().all(|b| *b == 0xAA));
        assert_eq!(disk.flush(), Ok(()));
    }

    #[test]
    fn mock_block_device_rejects_bad_args() {
        let mut disk = MockBlockDevice::new(512, 10);
        assert_eq!(disk.read_blocks(0, &mut [0u8; 100]), Err(NvmeError::InvalidArgument));
        assert_eq!(disk.read_blocks(9, &mut [0u8; 1024]), Err(NvmeError::InvalidArgument));
        assert_eq!(disk.write_blocks(10, &[0u8; 512]), Err(NvmeError::InvalidArgument));
    }
}
