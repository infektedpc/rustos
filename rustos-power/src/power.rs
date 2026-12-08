//! S-state power control: poweroff, sleep and reboot through the
//! FADT's PM1 control blocks and reset register.
//!
//! The write sequence is the ACPI fixed-hardware one: to enter a
//! sleep state, write `(SLP_TYP << 10) | SLP_EN` to the PM1a
//! control block, then the same value with the PM1b SLP_TYP to the
//! PM1b control block when one exists. `SLP_EN` is bit 13
//! (`0x2000`); SLP_TYP occupies bits 10–12. The SLP_TYP values come
//! from the `\_S5` object in the DSDT (see [`crate::aml`]) or from
//! the caller.
//!
//! All I/O goes through [`PortIo`], so host tests use [`MockPorts`]
//! (which records every write) and a kernel uses [`RealPorts`]
//! (x86_64 `out` instructions). Memory-mapped reset registers are
//! written with a volatile byte store — see [`PowerControl::reboot`].

use crate::aml::SlpTyp;
use crate::error::AcpiError;
use crate::fadt::Fadt;
use crate::tables::GenericAddress;

/// SLP_EN: the sleep-enable bit of a PM1 control register (bit 13).
pub const SLP_EN: u16 = 1 << 13;

/// Bit position of SLP_TYP in a PM1 control register (bits 10–12).
pub const SLP_TYP_SHIFT: u16 = 10;

/// The 16-bit value to write to a PM1 control block for a sleep
/// state with the given SLP_TYP: `(SLP_TYP << 10) | SLP_EN`.
pub const fn sleep_control_value(slp_typ: u8) -> u16 {
    (((slp_typ & 0x7) as u16) << SLP_TYP_SHIFT) | SLP_EN
}

/// Byte-wide x86 I/O-port access. Same contract as
/// `rustos-interrupts::ports::PortIo`, kept self-contained so this
/// crate has no sibling dependency.
pub trait PortIo {
    fn read_u8(&mut self, port: u16) -> u8;
    fn write_u8(&mut self, port: u16, value: u8);
    fn read_u16(&mut self, port: u16) -> u16 {
        let lo = self.read_u8(port) as u16;
        let hi = self.read_u8(port + 1) as u16;
        (hi << 8) | lo
    }
    fn write_u16(&mut self, port: u16, value: u16) {
        self.write_u8(port, value as u8);
        self.write_u8(port + 1, (value >> 8) as u8);
    }
}

/// In-memory fake ports for host tests. Covers the whole 16-bit
/// port space (the classic reset port, 0xCF9, is outside the low
/// 1 KiB). Every 16-bit write is appended to a log (up to 64
/// entries) so tests can assert exactly what the power code emitted,
/// in order.
pub struct MockPorts {
    regs: [u8; 65536],
    write_log: [(u16, u16); 64],
    write_log_len: usize,
}

impl MockPorts {
    pub fn new() -> Self {
        Self {
            regs: [0; 65536],
            write_log: [(0, 0); 64],
            write_log_len: 0,
        }
    }
    /// Number of 16-bit writes recorded.
    pub fn write_log_len(&self) -> usize {
        self.write_log_len
    }
    /// The `i`-th recorded write as `(port, value)`.
    pub fn write_log_entry(&self, i: usize) -> Option<(u16, u16)> {
        if i < self.write_log_len {
            Some(self.write_log[i])
        } else {
            None
        }
    }
    /// All recorded writes to `port`, in order.
    pub fn writes_to(&self, port: u16) -> [u16; 64] {
        let mut out = [0u16; 64];
        let mut n = 0;
        for i in 0..self.write_log_len {
            if self.write_log[i].0 == port && n < out.len() {
                out[n] = self.write_log[i].1;
                n += 1;
            }
        }
        out
    }
    /// How many writes went to `port`.
    pub fn write_count_to(&self, port: u16) -> usize {
        (0..self.write_log_len)
            .filter(|&i| self.write_log[i].0 == port)
            .count()
    }
}

impl Default for MockPorts {
    fn default() -> Self {
        Self::new()
    }
}

impl PortIo for MockPorts {
    fn read_u8(&mut self, port: u16) -> u8 {
        if (port as usize) < self.regs.len() {
            self.regs[port as usize]
        } else {
            0
        }
    }
    fn write_u8(&mut self, port: u16, value: u8) {
        if (port as usize) < self.regs.len() {
            self.regs[port as usize] = value;
        }
    }
    fn write_u16(&mut self, port: u16, value: u16) {
        if self.write_log_len < self.write_log.len() {
            self.write_log[self.write_log_len] = (port, value);
            self.write_log_len += 1;
        }
        self.write_u8(port, value as u8);
        self.write_u8(port + 1, (value >> 8) as u8);
    }
}

/// Real x86 I/O ports via the `in` / `out` instructions.
/// Only available on x86_64; on the host this struct is never
/// constructed.
#[cfg(target_arch = "x86_64")]
pub struct RealPorts;

#[cfg(target_arch = "x86_64")]
impl PortIo for RealPorts {
    fn read_u8(&mut self, port: u16) -> u8 {
        let value: u8;
        unsafe {
            core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
        }
        value
    }
    fn write_u8(&mut self, port: u16, value: u8) {
        unsafe {
            core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
        }
    }
    fn read_u16(&mut self, port: u16) -> u16 {
        let value: u16;
        unsafe {
            core::arch::asm!("in ax, dx", in("dx") port, out("ax") value, options(nomem, nostack, preserves_flags));
        }
        value
    }
    fn write_u16(&mut self, port: u16, value: u16) {
        unsafe {
            core::arch::asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
        }
    }
}

/// The PM1 control blocks, resolved to 16-bit I/O ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pm1Control {
    /// PM1a control block port (always present).
    pub pm1a: u16,
    /// PM1b control block port, when the platform has one.
    pub pm1b: Option<u16>,
}

impl Pm1Control {
    /// Resolve the PM1 control blocks from a parsed FADT, preferring
    /// the X_ GAS fields (revision 2+) and falling back to the
    /// legacy 32-bit ports. Errors when there is no usable PM1a
    /// block, or when a block lives outside I/O space or outside
    /// the 16-bit port range.
    pub fn from_fadt(fadt: &Fadt) -> Result<Self, AcpiError> {
        let pm1a = fadt
            .pm1a_control_block()?
            .as_io_port()
            .ok_or(AcpiError::AddressOutOfRange)?;
        let pm1b = match fadt.pm1b_control_block() {
            Some(gas) => Some(gas.as_io_port().ok_or(AcpiError::AddressOutOfRange)?),
            None => None,
        };
        Ok(Self { pm1a, pm1b })
    }
}

/// Everything the kernel needs to power the machine off, sleep it,
/// or reset it, derived once from the FADT (plus the `\_S5`
/// SLP_TYP values from the DSDT, when available).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerControl {
    /// PM1 control blocks.
    pub pm1: Pm1Control,
    /// Reset register (GAS) and value, when the FADT provides one.
    pub reset: Option<(GenericAddress, u8)>,
    /// SLP_TYP values for the S5 (soft-off) state, from the DSDT's
    /// `\_S5` object or from a caller override. `None` until
    /// [`PowerControl::with_s5_slp_typ`] (or a manual set) supplies
    /// them — `poweroff` refuses without them.
    pub s5_slp_typ: Option<SlpTyp>,
}

impl PowerControl {
    /// Build from a parsed FADT. Fails when the FADT has no usable
    /// PM1a control block; the reset register is optional.
    pub fn from_fadt(fadt: &Fadt) -> Result<Self, AcpiError> {
        Ok(Self {
            pm1: Pm1Control::from_fadt(fadt)?,
            reset: fadt.reset_register(),
            s5_slp_typ: None,
        })
    }

    /// Supply the S5 SLP_TYP values (from [`crate::aml::find_s5_slp_typ`]
    /// over the DSDT, or from the caller when the DSDT has no usable
    /// `\_S5`). Returns `self` for chaining.
    pub fn with_s5_slp_typ(mut self, typ: SlpTyp) -> Self {
        self.s5_slp_typ = Some(typ);
        self
    }

    /// Enter a sleep state: write `(SLP_TYP << 10) | SLP_EN` to the
    /// PM1a control block (with `typ.a`), then to the PM1b block
    /// (with `typ.b`) when one exists. On success the machine is
    /// entering the state — for S5 it normally never returns.
    pub fn sleep<P: PortIo>(&self, ports: &mut P, typ: SlpTyp) -> Result<(), AcpiError> {
        ports.write_u16(self.pm1.pm1a, sleep_control_value(typ.a));
        if let Some(pm1b) = self.pm1.pm1b {
            ports.write_u16(pm1b, sleep_control_value(typ.b));
        }
        Ok(())
    }

    /// Power the machine off (enter S5) using the stored SLP_TYP
    /// values. Returns [`AcpiError::NoSlpTyp`] when no S5 SLP_TYP
    /// values have been supplied — call [`PowerControl::with_s5_slp_typ`]
    /// first, or use [`PowerControl::sleep`] with explicit values.
    pub fn poweroff<P: PortIo>(&self, ports: &mut P) -> Result<(), AcpiError> {
        let typ = self.s5_slp_typ.ok_or(AcpiError::NoSlpTyp)?;
        self.sleep(ports, typ)
    }

    /// Reset the machine through the FADT reset register, when the
    /// firmware provides one. System-I/O reset registers are written
    /// through `ports`; system-memory reset registers are written
    /// with a volatile byte store to the mapped address (the caller
    /// must have the reset register's address mapped — the address
    /// comes straight from the validated FADT, so this is the same
    /// trust the PM1 port writes already place in the firmware).
    /// Returns [`AcpiError::NoResetRegister`] when the FADT has
    /// none, and [`AcpiError::AddressSpaceUnsupported`] for a reset
    /// register in any other address space.
    pub fn reboot<P: PortIo>(&self, ports: &mut P) -> Result<(), AcpiError> {
        let (reg, value) = self.reset.ok_or(AcpiError::NoResetRegister)?;
        match reg.address_space {
            GenericAddress::SYSTEM_IO => {
                let port = reg.as_io_port().ok_or(AcpiError::AddressOutOfRange)?;
                ports.write_u8(port, value);
                Ok(())
            }
            GenericAddress::SYSTEM_MEMORY => {
                unsafe {
                    core::ptr::write_volatile(reg.address as *mut u8, value);
                }
                Ok(())
            }
            _ => Err(AcpiError::AddressSpaceUnsupported),
        }
    }
}

/// Convenience: power off with an explicit SLP_TYP, without
/// building a [`PowerControl`] first.
pub fn poweroff_with<P: PortIo>(
    ports: &mut P,
    pm1: &Pm1Control,
    typ: SlpTyp,
) -> Result<(), AcpiError> {
    ports.write_u16(pm1.pm1a, sleep_control_value(typ.a));
    if let Some(pm1b) = pm1.pm1b {
        ports.write_u16(pm1b, sleep_control_value(typ.b));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tables;

    fn power_with_pm1b() -> (MockPorts, PowerControl) {
        let table = test_tables::build_fadt_rev1(0x400, 0x404, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        let power = PowerControl::from_fadt(&fadt)
            .unwrap()
            .with_s5_slp_typ(SlpTyp { a: 7, b: 7 });
        (MockPorts::new(), power)
    }

    #[test]
    fn sleep_control_value_encodes_slp_typ_and_en() {
        assert_eq!(sleep_control_value(7), (7 << 10) | 0x2000);
        assert_eq!(sleep_control_value(0), 0x2000);
        assert_eq!(sleep_control_value(5), (5 << 10) | 0x2000);
        // Values above 7 are masked to 3 bits.
        assert_eq!(sleep_control_value(0xFF), (7 << 10) | 0x2000);
    }

    #[test]
    fn poweroff_writes_pm1a_then_pm1b_with_slp_en() {
        let (mut ports, power) = power_with_pm1b();
        power.poweroff(&mut ports).unwrap();
        assert_eq!(ports.write_log_len(), 2);
        assert_eq!(ports.write_log_entry(0), Some((0x400, (7 << 10) | 0x2000)));
        assert_eq!(ports.write_log_entry(1), Some((0x404, (7 << 10) | 0x2000)));
    }

    #[test]
    fn poweroff_uses_distinct_slp_typ_per_block() {
        let (mut ports, power) = power_with_pm1b();
        power.sleep(&mut ports, SlpTyp { a: 5, b: 3 }).unwrap();
        assert_eq!(ports.write_log_entry(0), Some((0x400, (5 << 10) | 0x2000)));
        assert_eq!(ports.write_log_entry(1), Some((0x404, (3 << 10) | 0x2000)));
    }

    #[test]
    fn poweroff_without_pm1b_writes_once() {
        let table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        let power = PowerControl::from_fadt(&fadt)
            .unwrap()
            .with_s5_slp_typ(SlpTyp { a: 7, b: 0 });
        let mut ports = MockPorts::new();
        power.poweroff(&mut ports).unwrap();
        assert_eq!(ports.write_log_len(), 1);
        assert_eq!(ports.write_log_entry(0), Some((0x400, (7 << 10) | 0x2000)));
    }

    #[test]
    fn poweroff_without_slp_typ_refuses() {
        let table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        let power = PowerControl::from_fadt(&fadt).unwrap();
        let mut ports = MockPorts::new();
        assert_eq!(power.poweroff(&mut ports), Err(AcpiError::NoSlpTyp));
        assert_eq!(ports.write_log_len(), 0); // nothing was written
    }

    #[test]
    fn poweroff_with_explicit_slp_typ() {
        let table = test_tables::build_fadt_rev1(0x400, 0x404, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        let pm1 = Pm1Control::from_fadt(&fadt).unwrap();
        let mut ports = MockPorts::new();
        poweroff_with(&mut ports, &pm1, SlpTyp { a: 6, b: 6 }).unwrap();
        assert_eq!(ports.write_log_entry(0), Some((0x400, (6 << 10) | 0x2000)));
        assert_eq!(ports.write_log_entry(1), Some((0x404, (6 << 10) | 0x2000)));
    }

    #[test]
    fn pm1_control_prefers_x_fields() {
        // Legacy PM1a = 0x400, X_PM1a = I/O 0x1004: the X_ field wins.
        let table = test_tables::build_fadt_rev2_pm1_x(0x400, 0x1004, 0);
        let fadt = Fadt::parse(&table).unwrap();
        let pm1 = Pm1Control::from_fadt(&fadt).unwrap();
        assert_eq!(pm1.pm1a, 0x1004);
        assert_eq!(pm1.pm1b, None);
    }

    #[test]
    fn pm1_control_errors_without_pm1a() {
        let table = test_tables::build_fadt_rev1(0, 0, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(
            Pm1Control::from_fadt(&fadt),
            Err(AcpiError::NoPm1ControlBlock)
        );
        assert_eq!(
            PowerControl::from_fadt(&fadt),
            Err(AcpiError::NoPm1ControlBlock)
        );
    }

    #[test]
    fn reboot_writes_reset_value_to_io_port() {
        let table = test_tables::build_fadt_rev2_reset(0xCF9, 0x06);
        let fadt = Fadt::parse(&table).unwrap();
        let power = PowerControl::from_fadt(&fadt).unwrap();
        let mut ports = MockPorts::new();
        power.reboot(&mut ports).unwrap();
        // The reset write is a byte write to 0xCF9.
        assert_eq!(ports.read_u8(0xCF9), 0x06);
    }

    #[test]
    fn reboot_without_reset_register_refuses() {
        let table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        let power = PowerControl::from_fadt(&fadt).unwrap();
        let mut ports = MockPorts::new();
        assert_eq!(power.reboot(&mut ports), Err(AcpiError::NoResetRegister));
    }

    #[test]
    fn reboot_unsupported_address_space_refuses() {
        // Reset register in PCI config space (2): not writable by
        // this crate.
        let mut table = test_tables::build_fadt_rev2_reset(0xCF9, 0x06);
        table[116] = 2; // RESET_REG address space
        test_tables::fix_sdt_checksum(&mut table);
        let fadt = Fadt::parse(&table).unwrap();
        let power = PowerControl::from_fadt(&fadt).unwrap();
        let mut ports = MockPorts::new();
        assert_eq!(
            power.reboot(&mut ports),
            Err(AcpiError::AddressSpaceUnsupported)
        );
    }

    #[test]
    fn mock_ports_records_writes_in_order() {
        let mut ports = MockPorts::new();
        ports.write_u16(0x400, 0x3C00);
        ports.write_u16(0x404, 0x3C00);
        assert_eq!(ports.write_log_len(), 2);
        assert_eq!(ports.writes_to(0x400)[0], 0x3C00);
        assert_eq!(ports.write_count_to(0x404), 1);
        assert_eq!(ports.write_count_to(0x999), 0);
    }
}
