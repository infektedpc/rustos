//! One AHCI port as a [`BlockDevice`]: DMA reads/writes through the
//! command list, plus IDENTIFY and FLUSH CACHE.
//!
//! [`AhciDisk`] is generic over the MMIO backend ([`Mmio`]) and over
//! the DMA buffers ([`AhciDma`]). The driver never allocates DMA
//! memory itself: the kernel hands it physically-contiguous frames
//! (command list, FIS area, one command table, one data staging
//! buffer) with their physical addresses, and the driver only
//! programs the addresses into the HBA. All transfers are
//! synchronous and polling: issue the command in slot 0, spin
//! (bounded) until the CI bit clears, check TFD for ERR. No
//! interrupts are used — the HBA's interrupt enable is left off at
//! the port, so nothing can fire while a syscall polls.
//!
//! The data staging buffer bounds one transfer: `read_sectors` /
//! `write_sectors` chunk larger requests through it (the kernel
//! hands a 4 KiB staging buffer, so a rustfs block moves in one
//! command). IDENTIFY runs at bring-up and sets the sector count
//! from the device's own LBA48 total (words 100..103), falling
//! back to the LBA28 total (words 60..61).
//!
//! Host tests drive this against [`SimDisk`] (test-only, below):
//! a fake MMIO space that executes the issued command at once
//! against an in-memory disk image — the full issue/poll/copy
//! path, including the chunking, runs on the host with no hardware.

use crate::ahci::{
    build_command_table_cmd, AhciHba, CommandHeader, Mmio, ATA_FLUSH_CACHE_EXT, ATA_IDENTIFY,
    ATA_READ_DMA_EXT, ATA_WRITE_DMA_EXT, COMMAND_TABLE_SIZE, TFD_ERR,
};
use crate::block::{BlockDevice, BlockError};
use crate::SECTOR_SIZE;

/// DMA buffers the driver programs into the HBA. The implementor
/// owns the memory and reports each buffer's physical address; the
/// kernel's implementation allocates frames from its frame
/// allocator and addresses them through the physical-memory
/// mapping, host tests use ordinary boxed buffers and their
/// pointers as (fake) physical addresses.
pub trait AhciDma {
    /// Command list: 1024 bytes, 1 KiB aligned. Returns
    /// (buffer, physical address).
    fn command_list(&mut self) -> (&mut [u8], u64);
    /// FIS receive area: 256 bytes, 256-byte aligned. Returns
    /// (buffer, physical address).
    fn fis(&mut self) -> (&mut [u8], u64);
    /// Command table: 256 bytes, 128-byte aligned. Returns
    /// (buffer, physical address).
    fn command_table(&mut self) -> (&mut [u8], u64);
    /// Data staging buffer: a whole number of sectors. Returns
    /// (buffer, physical address).
    fn data_buffer(&mut self) -> (&mut [u8], u64);
}

/// Bounded spin for command completion: 1,000,000 polls of the CI
/// bit. A QEMU DMA op completes in microseconds; a million polls
/// is far past "slow" and into "the device is dead", so the
/// caller gets [`BlockError::Timeout`] instead of a hung boot.
pub const COMPLETION_POLLS: usize = 1_000_000;

/// One AHCI port (slot 0 only) as a sector device.
pub struct AhciDisk<M: Mmio, D: AhciDma> {
    hba: AhciHba<M>,
    dma: D,
    port: u8,
    sectors: u64,
}

impl<M: Mmio, D: AhciDma> AhciDisk<M, D> {
    /// Bring up `port`: enable the HBA, point the port at its DMA
    /// buffers, start the engine, IDENTIFY the device.
    ///
    /// Misaligned or undersized DMA buffers are [`BlockError::BadBuffer`]
    /// — the HBA would read garbage addresses otherwise — and a
    /// device that never answers IDENTIFY is [`BlockError::Timeout`]
    /// (or [`BlockError::DeviceError`] when it reports ERR).
    pub fn new(mut hba: AhciHba<M>, mut dma: D, port: u8) -> Result<Self, BlockError> {
        if port >= 32 {
            return Err(BlockError::BadBuffer);
        }
        // Validate (and zero) the DMA areas before the HBA can see
        // them: a stale command header in the list would be issued
        // on the first command.
        let (list, list_phys) = dma.command_list();
        if list.len() < 1024 || list_phys % 1024 != 0 {
            return Err(BlockError::BadBuffer);
        }
        list.iter_mut().for_each(|b| *b = 0);
        let (fis, fis_phys) = dma.fis();
        if fis.len() < 256 || fis_phys % 256 != 0 {
            return Err(BlockError::BadBuffer);
        }
        fis.iter_mut().for_each(|b| *b = 0);
        let (table, table_phys) = dma.command_table();
        if table.len() < COMMAND_TABLE_SIZE || table_phys % 128 != 0 {
            return Err(BlockError::BadBuffer);
        }
        table.iter_mut().for_each(|b| *b = 0);
        let (data, _) = dma.data_buffer();
        if data.is_empty() || data.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::BadBuffer);
        }
        hba.enable();
        hba.set_port_buffers(port, list_phys, fis_phys);
        hba.clear_serr(port);
        hba.start_port(port);
        let mut disk = Self { hba, dma, port, sectors: 0 };
        let sectors = disk.identify()?;
        disk.sectors = sectors;
        Ok(disk)
    }

    /// The port number this disk was brought up on.
    pub fn port(&self) -> u8 {
        self.port
    }

    /// The HBA (for diagnostics and test access to the MMIO backend).
    pub fn hba(&mut self) -> &mut AhciHba<M> {
        &mut self.hba
    }

    /// Bounds-check a request: whole sectors, inside the device.
    /// Returns the sector count.
    fn check(&self, lba: u64, buf_len: usize) -> Result<usize, BlockError> {
        if !buf_len.is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::BadBuffer);
        }
        let count = buf_len / SECTOR_SIZE;
        if lba
            .checked_add(count as u64)
            .is_none_or(|end| end > self.sectors)
        {
            return Err(BlockError::OutOfRange);
        }
        Ok(count)
    }

    /// Sectors per staging-buffer transfer.
    fn chunk_sectors(&mut self) -> usize {
        let (data, _) = self.dma.data_buffer();
        (data.len() / SECTOR_SIZE).clamp(1, 0xFFFF)
    }

    /// Issue one command in slot 0 and poll for completion.
    /// `data_len` is the staging-buffer transfer length (0 for a
    /// no-data command like FLUSH); the caller has already staged
    /// write data in the buffer, and reads it back after a read.
    fn run_command(
        &mut self,
        cmd: u8,
        lba: u64,
        count: u16,
        write: bool,
        data_len: usize,
    ) -> Result<(), BlockError> {
        let (data, data_phys) = self.dma.data_buffer();
        let _ = data;
        let (table, table_phys) = self.dma.command_table();
        let buffers: &[(u64, u32)] = if data_len == 0 {
            &[]
        } else {
            &[(data_phys, data_len as u32)]
        };
        let prdtl = build_command_table_cmd(table, lba, count, cmd, buffers);
        // Header into slot 0 of the command list.
        let header = CommandHeader::new(write, prdtl as u16, table_phys);
        let dwords = header.to_dwords();
        let (list, _) = self.dma.command_list();
        for (i, d) in dwords.iter().enumerate() {
            list[i * 4..i * 4 + 4].copy_from_slice(&d.to_le_bytes());
        }
        self.hba.clear_interrupt(self.port);
        self.hba.issue_command(self.port, 0);
        for _ in 0..COMPLETION_POLLS {
            if !self.hba.command_busy(self.port, 0) {
                if self.hba.port_tfd(self.port) & TFD_ERR != 0 {
                    return Err(BlockError::DeviceError);
                }
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(BlockError::Timeout)
    }

    /// IDENTIFY DEVICE: one 512-byte block in the staging buffer.
    /// The sector count comes from the LBA48 total (words
    /// 100..103), or the LBA28 total (words 60..61) when the
    /// device reports no LBA48 total.
    fn identify(&mut self) -> Result<u64, BlockError> {
        self.run_command(ATA_IDENTIFY, 0, 1, false, SECTOR_SIZE)?;
        let (data, _) = self.dma.data_buffer();
        let word = |i: usize| -> u16 {
            u16::from_le_bytes([data[i * 2], data[i * 2 + 1]])
        };
        let lba48 = ((word(103) as u64) << 48)
            | ((word(102) as u64) << 32)
            | ((word(101) as u64) << 16)
            | (word(100) as u64);
        if lba48 != 0 {
            return Ok(lba48);
        }
        let lba28 = ((word(61) as u64) << 16) | (word(60) as u64);
        if lba28 != 0 {
            return Ok(lba28);
        }
        Err(BlockError::DeviceError)
    }
}

impl<M: Mmio, D: AhciDma> BlockDevice for AhciDisk<M, D> {
    fn sector_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let count = self.check(lba, buf.len())?;
        let chunk = self.chunk_sectors();
        let mut done = 0usize;
        while done < count {
            let n = (count - done).min(chunk);
            let len = n * SECTOR_SIZE;
            self.run_command(ATA_READ_DMA_EXT, lba + done as u64, n as u16, false, len)?;
            let (data, _) = self.dma.data_buffer();
            buf[done * SECTOR_SIZE..(done + n) * SECTOR_SIZE]
                .copy_from_slice(&data[..len]);
            done += n;
        }
        Ok(())
    }

    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let count = self.check(lba, buf.len())?;
        let chunk = self.chunk_sectors();
        let mut done = 0usize;
        while done < count {
            let n = (count - done).min(chunk);
            let len = n * SECTOR_SIZE;
            {
                let (data, _) = self.dma.data_buffer();
                data[..len]
                    .copy_from_slice(&buf[done * SECTOR_SIZE..(done + n) * SECTOR_SIZE]);
            }
            self.run_command(ATA_WRITE_DMA_EXT, lba + done as u64, n as u16, true, len)?;
            done += n;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.run_command(ATA_FLUSH_CACHE_EXT, 0, 0, false, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ahci::{
        MockMmio, CMD_FR, CMD_FRE, HBA_PI, HBA_PORTS_BASE, PORT_CI, PORT_CLB, PORT_CLBU, PORT_CMD,
        PORT_SIG, PORT_SSTS, PORT_TFD, SIG_SATA,
    };

    /// DMA buffers backed by host allocations, with the alignment
    /// the HBA requires (a plain `Box<[u8; 1024]>` is only
    /// 1-aligned, which `AhciDisk::new` would reject).
    #[repr(align(1024))]
    struct Aligned1K([u8; 1024]);
    #[repr(align(256))]
    struct Aligned256([u8; 256]);

    struct TestDma {
        cmd_list: Box<Aligned1K>,
        fis: Box<Aligned256>,
        cmd_table: Box<Aligned256>,
        data: Box<[u8; 4096]>,
    }

    impl TestDma {
        fn new() -> Self {
            Self {
                cmd_list: Box::new(Aligned1K([0; 1024])),
                fis: Box::new(Aligned256([0; 256])),
                cmd_table: Box::new(Aligned256([0; 256])),
                data: Box::new([0; 4096]),
            }
        }
    }

    impl AhciDma for TestDma {
        fn command_list(&mut self) -> (&mut [u8], u64) {
            let phys = self.cmd_list.0.as_ptr() as u64;
            (self.cmd_list.0.as_mut(), phys)
        }
        fn fis(&mut self) -> (&mut [u8], u64) {
            let phys = self.fis.0.as_ptr() as u64;
            (self.fis.0.as_mut(), phys)
        }
        fn command_table(&mut self) -> (&mut [u8], u64) {
            let phys = self.cmd_table.0.as_ptr() as u64;
            (self.cmd_table.0.as_mut(), phys)
        }
        fn data_buffer(&mut self) -> (&mut [u8], u64) {
            let phys = self.data.as_ptr() as u64;
            (self.data.as_mut(), phys)
        }
    }

    /// DMA buffers with deliberately bad alignment (plain boxes):
    /// `AhciDisk::new` must reject them instead of programming
    /// the HBA with an unaligned command list.
    struct UnalignedDma {
        cmd_list: Box<[u8; 1024]>,
        fis: Box<[u8; 256]>,
        cmd_table: Box<[u8; 256]>,
        data: Box<[u8; 4096]>,
    }

    impl AhciDma for UnalignedDma {
        fn command_list(&mut self) -> (&mut [u8], u64) {
            let phys = self.cmd_list.as_ptr() as u64;
            (self.cmd_list.as_mut(), phys)
        }
        fn fis(&mut self) -> (&mut [u8], u64) {
            let phys = self.fis.as_ptr() as u64;
            (self.fis.as_mut(), phys)
        }
        fn command_table(&mut self) -> (&mut [u8], u64) {
            let phys = self.cmd_table.as_ptr() as u64;
            (self.cmd_table.as_mut(), phys)
        }
        fn data_buffer(&mut self) -> (&mut [u8], u64) {
            let phys = self.data.as_ptr() as u64;
            (self.data.as_mut(), phys)
        }
    }

    /// A synchronous fake AHCI device for host tests: the MMIO
    /// register space is a [`MockMmio`], and writing the CI bit
    /// executes the command at once against the in-memory disk —
    /// the driver cannot tell it apart from hardware that
    /// completes instantly. FIS-receive rises when FRE is set,
    /// like real hardware.
    struct SimDisk {
        regs: MockMmio,
        disk: Vec<u8>,
    }

    impl SimDisk {
        fn new(sectors: u64) -> Self {
            let mut regs = MockMmio::new(4096);
            regs.set(HBA_PI, 1);
            regs.set(HBA_PORTS_BASE + PORT_SSTS, 3);
            regs.set(HBA_PORTS_BASE + PORT_SIG, SIG_SATA);
            regs.set(HBA_PORTS_BASE + PORT_TFD, crate::ahci::TFD_DRDY);
            Self { regs, disk: alloc::vec![0u8; sectors as usize * SECTOR_SIZE] }
        }

        /// The disk image (the "medium"), for test assertions.
        fn backing(&self) -> &[u8] {
            &self.disk
        }

        /// Execute the command the driver issued in slot 0 of
        /// port 0: read the command list/table through the host
        /// pointers the driver programmed, move the bytes, clear
        /// CI, report DRDY.
        fn complete_command(&mut self) {
            let clb = (self.regs.get(HBA_PORTS_BASE + PORT_CLB) as u64)
                | ((self.regs.get(HBA_PORTS_BASE + PORT_CLBU) as u64) << 32);
            let hdr = unsafe { core::slice::from_raw_parts(clb as *const u32, 8) };
            let ctba = (hdr[2] as u64) | ((hdr[3] as u64) << 32);
            let table =
                unsafe { core::slice::from_raw_parts(ctba as *const u8, COMMAND_TABLE_SIZE) };
            let cmd = table[2];
            let lba = (table[4] as u64)
                | ((table[5] as u64) << 8)
                | ((table[6] as u64) << 16)
                | ((table[8] as u64) << 24)
                | ((table[9] as u64) << 32)
                | ((table[10] as u64) << 40);
            let count = (table[12] as u16) | ((table[13] as u16) << 8);
            let prdt_addr = (u32::from_le_bytes(table[128..132].try_into().unwrap()) as u64)
                | ((u32::from_le_bytes(table[132..136].try_into().unwrap()) as u64) << 32);
            match cmd {
                ATA_READ_DMA_EXT => {
                    let n = (count as usize) * SECTOR_SIZE;
                    let src = lba as usize * SECTOR_SIZE;
                    let dst =
                        unsafe { core::slice::from_raw_parts_mut(prdt_addr as *mut u8, n) };
                    dst.copy_from_slice(&self.disk[src..src + n]);
                }
                ATA_WRITE_DMA_EXT => {
                    let n = (count as usize) * SECTOR_SIZE;
                    let src = unsafe { core::slice::from_raw_parts(prdt_addr as *const u8, n) };
                    let dst = lba as usize * SECTOR_SIZE;
                    self.disk[dst..dst + n].copy_from_slice(src);
                }
                ATA_IDENTIFY => {
                    // Words 60..61 (LBA28) and 100..103 (LBA48)
                    // both carry the total sector count.
                    let mut ident = [0u8; 512];
                    let total = (self.disk.len() / SECTOR_SIZE) as u64;
                    ident[120..122].copy_from_slice(&(total as u16).to_le_bytes());
                    ident[122..124].copy_from_slice(&((total >> 16) as u16).to_le_bytes());
                    ident[200..208].copy_from_slice(&total.to_le_bytes());
                    let dst =
                        unsafe { core::slice::from_raw_parts_mut(prdt_addr as *mut u8, 512) };
                    dst.copy_from_slice(&ident);
                }
                ATA_FLUSH_CACHE_EXT => {}
                _ => {}
            }
            let ci = self.regs.get(HBA_PORTS_BASE + PORT_CI);
            self.regs.set(HBA_PORTS_BASE + PORT_CI, ci & !1);
            self.regs.set(HBA_PORTS_BASE + PORT_TFD, crate::ahci::TFD_DRDY);
        }
    }

    impl Mmio for SimDisk {
        fn read_u32(&mut self, offset: u32) -> u32 {
            self.regs.get(offset)
        }
        fn write_u32(&mut self, offset: u32, value: u32) {
            self.regs.set(offset, value);
            // FRE set -> FR rises, like real hardware.
            if offset == HBA_PORTS_BASE + PORT_CMD && value & CMD_FRE != 0 {
                self.regs.set(offset, value | CMD_FR);
            }
            // CI bit set -> the device runs the command at once.
            if offset == HBA_PORTS_BASE + PORT_CI && value & 1 != 0 {
                self.complete_command();
            }
        }
    }

    #[test]
    fn identify_reports_the_sim_sector_count() {
        let sim = SimDisk::new(2048);
        let hba = AhciHba::new(sim);
        let disk = AhciDisk::new(hba, TestDma::new(), 0).unwrap();
        assert_eq!(disk.port(), 0);
        assert_eq!(disk.sector_count(), 2048);
        assert_eq!(disk.sector_size(), 512);
    }

    #[test]
    fn read_write_roundtrip_chunks_through_the_staging_buffer() {
        let sim = SimDisk::new(2048);
        let hba = AhciHba::new(sim);
        let mut disk = AhciDisk::new(hba, TestDma::new(), 0).unwrap();
        // 16 sectors = 8 KiB: twice the 4 KiB staging buffer, so
        // the chunking loop runs twice for one call.
        let mut w = [0u8; 16 * SECTOR_SIZE];
        for (i, b) in w.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        disk.write_sectors(100, &w).unwrap();
        let mut r = [0u8; 16 * SECTOR_SIZE];
        disk.read_sectors(100, &mut r).unwrap();
        assert_eq!(r, w);
        // And the bytes really landed on the medium, not just in
        // the staging buffer: read the sim's backing store through
        // the HBA.
        let medium = disk.hba().mmio().backing();
        assert_eq!(&medium[100 * SECTOR_SIZE..116 * SECTOR_SIZE], &w[..]);
        // Untouched sectors are still zero.
        let mut z = [0xFFu8; SECTOR_SIZE];
        disk.read_sectors(0, &mut z).unwrap();
        assert!(z.iter().all(|b| *b == 0));
        // A single-sector write at the last sector works.
        disk.write_sectors(2047, &[0xABu8; SECTOR_SIZE]).unwrap();
        let mut last = [0u8; SECTOR_SIZE];
        disk.read_sectors(2047, &mut last).unwrap();
        assert!(last.iter().all(|b| *b == 0xAB));
        disk.flush().unwrap();
    }

    #[test]
    fn out_of_range_and_bad_buffer() {
        let sim = SimDisk::new(16);
        let hba = AhciHba::new(sim);
        let mut disk = AhciDisk::new(hba, TestDma::new(), 0).unwrap();
        let mut buf = [0u8; SECTOR_SIZE];
        assert_eq!(disk.read_sectors(16, &mut buf), Err(BlockError::OutOfRange));
        assert_eq!(disk.read_sectors(15, &mut buf), Ok(()));
        let mut buf2 = [0u8; 2 * SECTOR_SIZE];
        assert_eq!(disk.read_sectors(15, &mut buf2), Err(BlockError::OutOfRange));
        assert_eq!(disk.write_sectors(0, &[0u8; 100]), Err(BlockError::BadBuffer));
        assert_eq!(disk.read_sectors(0, &mut [0u8; 100]), Err(BlockError::BadBuffer));
    }

    #[test]
    fn misaligned_dma_buffers_are_rejected() {
        // Plain boxes are not 1 KiB aligned (the allocator only
        // guarantees 16), so `new` must refuse them.
        let sim = SimDisk::new(16);
        let hba = AhciHba::new(sim);
        let dma = UnalignedDma {
            cmd_list: Box::new([0; 1024]),
            fis: Box::new([0; 256]),
            cmd_table: Box::new([0; 256]),
            data: Box::new([0; 4096]),
        };
        assert_eq!(AhciDisk::new(hba, dma, 0).err(), Some(BlockError::BadBuffer));
    }

    #[test]
    fn timeout_when_the_device_never_completes() {
        // A bare MockMmio never clears CI: IDENTIFY never
        // completes, so bring-up times out instead of hanging.
        let mut mmio = MockMmio::new(4096);
        mmio.set(HBA_PI, 1);
        let p0 = HBA_PORTS_BASE;
        mmio.set(p0 + PORT_SSTS, 3);
        mmio.set(p0 + PORT_SIG, SIG_SATA);
        mmio.set(p0 + PORT_TFD, crate::ahci::TFD_DRDY);
        let hba = AhciHba::new(mmio);
        assert_eq!(AhciDisk::new(hba, TestDma::new(), 0).err(), Some(BlockError::Timeout));
    }

    #[test]
    fn device_error_when_tfd_reports_err() {
        // The sim reports ERR in TFD after a command: the driver
        // must surface DeviceError, not a silent success.
        struct ErrSim {
            regs: MockMmio,
        }
        impl Mmio for ErrSim {
            fn read_u32(&mut self, offset: u32) -> u32 {
                self.regs.get(offset)
            }
            fn write_u32(&mut self, offset: u32, value: u32) {
                self.regs.set(offset, value);
                if offset == HBA_PORTS_BASE + PORT_CMD && value & CMD_FRE != 0 {
                    self.regs.set(offset, value | CMD_FR);
                }
                if offset == HBA_PORTS_BASE + PORT_CI && value & 1 != 0 {
                    // Complete at once, but with ERR set.
                    let ci = self.regs.get(HBA_PORTS_BASE + PORT_CI);
                    self.regs.set(HBA_PORTS_BASE + PORT_CI, ci & !1);
                    self.regs
                        .set(HBA_PORTS_BASE + PORT_TFD, crate::ahci::TFD_ERR);
                }
            }
        }
        let mut regs = MockMmio::new(4096);
        regs.set(HBA_PI, 1);
        regs.set(HBA_PORTS_BASE + PORT_SSTS, 3);
        regs.set(HBA_PORTS_BASE + PORT_SIG, SIG_SATA);
        let hba = AhciHba::new(ErrSim { regs });
        // IDENTIFY itself errors, so bring-up fails with
        // DeviceError.
        assert_eq!(
            AhciDisk::new(hba, TestDma::new(), 0).err(),
            Some(BlockError::DeviceError)
        );
    }
}
