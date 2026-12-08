//! Fixed ACPI Description Table (FADT, signature `"FACP"`).
//!
//! Field offsets follow the ACPI specification (and the `acpi`
//! crate's packed layout): the legacy 32-bit register blocks sit
//! right after the header, the `Flags` field is at offset 112, the
//! reset register (a 12-byte Generic Address Structure) is at 116,
//! `RESET_VALUE` at 128, `X_FIRMWARE_CTRL` at 132, `X_DSDT` at 140,
//! and the extended `X_PM1a/b_CNT_BLK` GAS fields at 172 / 184.
//! A revision-1 FADT is 116 bytes, revision 2 is 244, revision 5+
//! is 276. Fields past the table's declared length parse as absent
//! (zero address) instead of erroring, so a short-but-valid older
//! table still parses.
//!
//! Where a register has both a legacy 32-bit field and an X_
//! 64-bit GAS field, the accessors prefer the X_ field when the
//! table is revision 2+ and the X_ address is non-zero, and fall
//! back to the legacy field otherwise — exactly the rule the ACPI
//! spec prescribes.

use crate::error::AcpiError;
use crate::tables::{parse_sdt, read_u16, read_u32, read_u64, GenericAddress, SdtHeader};

/// Minimum FADT length: revision 1 ends after `Flags` (offset 112).
pub const FADT_MIN_LEN: usize = 116;
/// Revision-2 FADT length (ends after `X_GPE1_BLK`).
pub const FADT_REV2_LEN: usize = 244;
/// Revision-5+ FADT length (ends after the hypervisor vendor ID).
pub const FADT_REV5_LEN: usize = 276;

/// Bit 20 of the FADT `Flags` field: hardware-reduced ACPI — the
/// fixed-hardware register blocks (including the PM1 blocks) do not
/// exist on this platform.
pub const FADT_FLAG_HW_REDUCED: u32 = 1 << 20;

/// The Fixed ACPI Description Table, parsed into owned fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fadt {
    /// Parsed SDT header.
    pub header: SdtHeader,
    /// 32-bit physical address of the FACS.
    pub firmware_ctrl: u32,
    /// 32-bit physical address of the DSDT.
    pub dsdt_address: u32,
    /// Preferred power-management profile (0 = unspecified,
    /// 1 = desktop, 2 = mobile, …).
    pub preferred_pm_profile: u8,
    /// SCI interrupt vector (8259) or GSI.
    pub sci_interrupt: u16,
    /// System port of the SMI command port (0 = no SMM).
    pub smi_command: u32,
    /// Value to write to `smi_command` to enable ACPI.
    pub acpi_enable: u8,
    /// Value to write to `smi_command` to disable ACPI.
    pub acpi_disable: u8,
    /// Legacy PM1a event block (I/O port, 0 = absent).
    pub pm1a_event_block: u32,
    /// Legacy PM1b event block (I/O port, 0 = absent).
    pub pm1b_event_block: u32,
    /// Legacy PM1a control block (I/O port, 0 = absent).
    pub pm1a_control_block: u32,
    /// Legacy PM1b control block (I/O port, 0 = absent).
    pub pm1b_control_block: u32,
    /// Legacy PM2 control block (I/O port, 0 = absent).
    pub pm2_control_block: u32,
    /// Legacy PM timer block (I/O port, 0 = absent).
    pub pm_timer_block: u32,
    /// Legacy GPE0 block (I/O port, 0 = absent).
    pub gpe0_block: u32,
    /// Legacy GPE1 block (I/O port, 0 = absent).
    pub gpe1_block: u32,
    /// Byte length of the PM1 event blocks.
    pub pm1_event_length: u8,
    /// Byte length of the PM1 control blocks.
    pub pm1_control_length: u8,
    /// Miscellaneous fixed-feature flags (bit 20 = hardware-reduced).
    pub flags: u32,
    /// Reset register (GAS). Zero address when the table is
    /// revision 1 or the firmware provides no reset register.
    pub reset_reg: GenericAddress,
    /// Value to write to [`Fadt::reset_reg`] to reset the machine.
    pub reset_value: u8,
    /// 64-bit FACS address (0 when revision < 2).
    pub x_firmware_ctrl: u64,
    /// 64-bit DSDT address (0 when revision < 2).
    pub x_dsdt_address: u64,
    /// Extended PM1a event block (GAS, zero when absent).
    pub x_pm1a_event_block: GenericAddress,
    /// Extended PM1b event block (GAS, zero when absent).
    pub x_pm1b_event_block: GenericAddress,
    /// Extended PM1a control block (GAS, zero when absent).
    pub x_pm1a_control_block: GenericAddress,
    /// Extended PM1b control block (GAS, zero when absent).
    pub x_pm1b_control_block: GenericAddress,
    /// Extended PM2 control block (GAS, zero when absent).
    pub x_pm2_control_block: GenericAddress,
    /// Extended PM timer block (GAS, zero when absent).
    pub x_pm_timer_block: GenericAddress,
    /// Extended GPE0 block (GAS, zero when absent).
    pub x_gpe0_block: GenericAddress,
    /// Extended GPE1 block (GAS, zero when absent).
    pub x_gpe1_block: GenericAddress,
    /// Sleep control register (GAS, revision 5+; zero when absent).
    pub sleep_control_reg: GenericAddress,
    /// Sleep status register (GAS, revision 5+; zero when absent).
    pub sleep_status_reg: GenericAddress,
}

impl Fadt {
    /// Parse and validate a FADT buffer (signature `"FACP"`).
    /// Requires at least a revision-1 length (116 bytes); X_
    /// fields past the end of a short table parse as absent.
    pub fn parse(bytes: &[u8]) -> Result<Self, AcpiError> {
        let header = parse_sdt(bytes, b"FACP")?;
        if header.length as usize > bytes.len() {
            return Err(AcpiError::BadLength);
        }
        if (header.length as usize) < FADT_MIN_LEN {
            return Err(AcpiError::BadLength);
        }
        // Only revision 2+ tables carry the X_ fields and the reset
        // register; a revision-1 table ends at offset 116.
        let rev2 = header.revision >= 2;
        let gas = |offset: usize| {
            if rev2 {
                GenericAddress::parse_or_zero(bytes, offset)
            } else {
                GenericAddress::default()
            }
        };
        Ok(Self {
            header,
            firmware_ctrl: read_u32(bytes, 36).unwrap_or(0),
            dsdt_address: read_u32(bytes, 40).unwrap_or(0),
            preferred_pm_profile: bytes.get(45).copied().unwrap_or(0),
            sci_interrupt: read_u16(bytes, 46).unwrap_or(0),
            smi_command: read_u32(bytes, 48).unwrap_or(0),
            acpi_enable: bytes.get(52).copied().unwrap_or(0),
            acpi_disable: bytes.get(53).copied().unwrap_or(0),
            pm1a_event_block: read_u32(bytes, 56).unwrap_or(0),
            pm1b_event_block: read_u32(bytes, 60).unwrap_or(0),
            pm1a_control_block: read_u32(bytes, 64).unwrap_or(0),
            pm1b_control_block: read_u32(bytes, 68).unwrap_or(0),
            pm2_control_block: read_u32(bytes, 72).unwrap_or(0),
            pm_timer_block: read_u32(bytes, 76).unwrap_or(0),
            gpe0_block: read_u32(bytes, 80).unwrap_or(0),
            gpe1_block: read_u32(bytes, 84).unwrap_or(0),
            pm1_event_length: bytes.get(88).copied().unwrap_or(0),
            pm1_control_length: bytes.get(89).copied().unwrap_or(0),
            flags: read_u32(bytes, 112).unwrap_or(0),
            reset_reg: gas(116),
            reset_value: if rev2 {
                bytes.get(128).copied().unwrap_or(0)
            } else {
                0
            },
            x_firmware_ctrl: if rev2 {
                read_u64(bytes, 132).unwrap_or(0)
            } else {
                0
            },
            x_dsdt_address: if rev2 {
                read_u64(bytes, 140).unwrap_or(0)
            } else {
                0
            },
            x_pm1a_event_block: gas(148),
            x_pm1b_event_block: gas(160),
            x_pm1a_control_block: gas(172),
            x_pm1b_control_block: gas(184),
            x_pm2_control_block: gas(196),
            x_pm_timer_block: gas(208),
            x_gpe0_block: gas(220),
            x_gpe1_block: gas(232),
            sleep_control_reg: gas(244),
            sleep_status_reg: gas(256),
        })
    }

    /// True when the `HARDWARE_REDUCED_ACPI` flag is set: the
    /// fixed-hardware register blocks do not exist, and PM1
    /// poweroff/sleep through this table is not available.
    pub fn hardware_reduced(&self) -> bool {
        self.flags & FADT_FLAG_HW_REDUCED != 0
    }

    /// The DSDT address, preferring the 64-bit `X_DSDT` field when
    /// it is present and falling back to the legacy 32-bit field.
    pub fn dsdt(&self) -> u64 {
        if self.x_dsdt_address != 0 {
            self.x_dsdt_address
        } else {
            self.dsdt_address as u64
        }
    }

    /// The FACS address, preferring the 64-bit `X_FIRMWARE_CTRL`
    /// field when it is present.
    pub fn firmware_ctrl_addr(&self) -> u64 {
        if self.x_firmware_ctrl != 0 {
            self.x_firmware_ctrl
        } else {
            self.firmware_ctrl as u64
        }
    }

    /// The PM1a control block: the X_ GAS field when the table is
    /// revision 2+ and it is present, otherwise the legacy 32-bit
    /// port (as a system-I/O GAS). Errors when neither is present.
    pub fn pm1a_control_block(&self) -> Result<GenericAddress, AcpiError> {
        if self.x_pm1a_control_block.is_present() {
            return Ok(self.x_pm1a_control_block);
        }
        if self.pm1a_control_block != 0 {
            return Ok(GenericAddress {
                address_space: GenericAddress::SYSTEM_IO,
                bit_width: self.pm1_control_length * 8,
                bit_offset: 0,
                access_size: 0,
                address: self.pm1a_control_block as u64,
            });
        }
        Err(AcpiError::NoPm1ControlBlock)
    }

    /// The PM1b control block, if one exists (`None` when the
    /// platform has a single PM1 block). Same X_-first rule as
    /// [`Fadt::pm1a_control_block`].
    pub fn pm1b_control_block(&self) -> Option<GenericAddress> {
        if self.x_pm1b_control_block.is_present() {
            return Some(self.x_pm1b_control_block);
        }
        if self.pm1b_control_block != 0 {
            return Some(GenericAddress {
                address_space: GenericAddress::SYSTEM_IO,
                bit_width: self.pm1_control_length * 8,
                bit_offset: 0,
                access_size: 0,
                address: self.pm1b_control_block as u64,
            });
        }
        None
    }

    /// The PM1a event block (X_ first, legacy fallback), or `None`
    /// when the table carries no PM1a event block.
    pub fn pm1a_event_block(&self) -> Option<GenericAddress> {
        if self.x_pm1a_event_block.is_present() {
            return Some(self.x_pm1a_event_block);
        }
        if self.pm1a_event_block != 0 {
            return Some(GenericAddress {
                address_space: GenericAddress::SYSTEM_IO,
                bit_width: self.pm1_event_length * 8,
                bit_offset: 0,
                access_size: 0,
                address: self.pm1a_event_block as u64,
            });
        }
        None
    }

    /// The reset register and the value to write to it, or `None`
    /// when the FADT provides no reset register (revision 1, or a
    /// zero address). The caller still has to check the address
    /// space: system I/O is a port write, system memory is an MMIO
    /// write — see [`crate::power::PowerControl::reboot`].
    pub fn reset_register(&self) -> Option<(GenericAddress, u8)> {
        if self.reset_reg.is_present() {
            Some((self.reset_reg, self.reset_value))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_tables;

    #[test]
    fn fadt_rev1_legacy_pm1_blocks() {
        let table = test_tables::build_fadt_rev1(0x400, 0x000, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(fadt.header.revision, 1);
        assert_eq!(fadt.dsdt(), 0x1000);
        let pm1a = fadt.pm1a_control_block().unwrap();
        assert!(pm1a.is_io());
        assert_eq!(pm1a.as_io_port(), Some(0x400));
        assert_eq!(fadt.pm1b_control_block(), None);
        assert_eq!(fadt.reset_register(), None);
        assert!(!fadt.hardware_reduced());
    }

    #[test]
    fn fadt_rev2_x_fields_win_over_legacy() {
        // Legacy PM1a = 0x400, X_PM1a = I/O 0x1004: the X_ field wins.
        let table = test_tables::build_fadt_rev2_pm1_x(0x400, 0x1004, 0);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(fadt.header.revision, 2);
        assert_eq!(
            fadt.pm1a_control_block().unwrap().as_io_port(),
            Some(0x1004)
        );
        assert_eq!(fadt.dsdt(), 0x7F00_1000); // X_DSDT wins over legacy DSDT
        assert_eq!(fadt.firmware_ctrl_addr(), 0x7F00_2000);
    }

    #[test]
    fn fadt_rev2_x_fields_fall_back_when_zero() {
        // X_PM1a address is zero: fall back to the legacy port.
        let table = test_tables::build_fadt_rev2_pm1_x(0x400, 0, 0);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(fadt.pm1a_control_block().unwrap().as_io_port(), Some(0x400));
    }

    #[test]
    fn fadt_rev2_pm1b_from_x_field() {
        let table = test_tables::build_fadt_rev2_pm1_x(0x400, 0x1004, 0x1008);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(
            fadt.pm1b_control_block().unwrap().as_io_port(),
            Some(0x1008)
        );
    }

    #[test]
    fn fadt_rev2_reset_register() {
        let table = test_tables::build_fadt_rev2_reset(0xCF9, 0x06);
        let fadt = Fadt::parse(&table).unwrap();
        let (reg, value) = fadt.reset_register().unwrap();
        assert!(reg.is_io());
        assert_eq!(reg.as_io_port(), Some(0xCF9));
        assert_eq!(value, 0x06);
    }

    #[test]
    fn fadt_rev2_no_reset_register_when_zero() {
        let table = test_tables::build_fadt_rev2_reset(0, 0);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(fadt.reset_register(), None);
    }

    #[test]
    fn fadt_hardware_reduced_flag() {
        let mut table = test_tables::build_fadt_rev2_pm1_x(0x400, 0, 0);
        // Set the HARDWARE_REDUCED_ACPI flag (bit 20 of Flags @ 112).
        let flags = u32::from_le_bytes([table[112], table[113], table[114], table[115]]);
        table[112..116].copy_from_slice(&(flags | FADT_FLAG_HW_REDUCED).to_le_bytes());
        test_tables::fix_sdt_checksum(&mut table);
        let fadt = Fadt::parse(&table).unwrap();
        assert!(fadt.hardware_reduced());
    }

    #[test]
    fn fadt_rejects_bad_signature() {
        let table = test_tables::build_madt(0xFEE0_0000, &[]);
        assert_eq!(Fadt::parse(&table), Err(AcpiError::BadSignature));
    }

    #[test]
    fn fadt_rejects_bad_checksum() {
        let mut table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        table[60] ^= 0xFF;
        assert_eq!(Fadt::parse(&table), Err(AcpiError::BadChecksum));
    }

    #[test]
    fn fadt_rejects_too_short_table() {
        // A FADT shorter than 116 bytes is malformed, even with a
        // valid header checksum.
        let mut table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        table.truncate(100);
        table[4..8].copy_from_slice(&100u32.to_le_bytes());
        test_tables::fix_sdt_checksum(&mut table);
        assert_eq!(Fadt::parse(&table), Err(AcpiError::BadLength));
    }

    #[test]
    fn fadt_no_pm1a_is_an_error() {
        let table = test_tables::build_fadt_rev1(0, 0, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        assert_eq!(fadt.pm1a_control_block(), Err(AcpiError::NoPm1ControlBlock));
    }

    #[test]
    fn fadt_pm1_event_block_fallback() {
        let table = test_tables::build_fadt_rev1(0x400, 0, 0x1000);
        let fadt = Fadt::parse(&table).unwrap();
        // The rev-1 builder sets the PM1a event block to 0x400.
        assert_eq!(fadt.pm1a_event_block().unwrap().as_io_port(), Some(0x400));
    }
}
