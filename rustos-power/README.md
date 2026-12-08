# rustos-power

`no_std` ACPI discovery and power control for a Rust OS. Core only,
no external crates. Host-testable: every table parses from byte
slices and every port write goes through a trait, so tests use
in-memory mocks.

| Module | Job | Notes |
|---|---|---|
| `rsdp` | RSDP discovery | BIOS scan (EBDA + `0xE0000–0xFFFFF`) or the UEFI handoff; v1/v2 checksum validation |
| `tables` | SDT header, checksums, GAS, RSDT/XSDT | entry enumeration, malformed-table rejection |
| `fadt` | Fixed ACPI Description Table (`FACP`) | revision-aware: legacy + X_ PM1 blocks, reset register |
| `madt` | Multiple APIC Description Table (`APIC`) | local-APIC / I/O-APIC entries, real APIC bases |
| `aml` | Minimal `\_S5` scanner | extracts SLP_TYP values from DSDT bytes — no AML interpreter |
| `power` | S-state poweroff / sleep / reboot | `(SLP_TYP << 10) \| SLP_EN` to PM1a/PM1b, reset register |

## Finding the tables

```rust
use rustos_power::{discover_rsdp, BiosMemory, Rsdp, Rsdt, Xsdt, Fadt, Madt};

// 1. Find the RSDP: BIOS scan, or the address the bootloader got
//    from the EFI configuration table (UEFI path — this crate never
//    pretends to read UEFI tables itself).
let rsdp_addr = discover_rsdp(&mem).expect("no RSDP");
let rsdp = Rsdp::parse_from(&mem, rsdp_addr).unwrap();

// 2. Walk the XSDT (preferred when revision 2+) or the RSDT.
let xsdt = Xsdt::parse(&mem_bytes_at(rsdp.xsdt_address)).unwrap();
for addr in xsdt.entries() {
    // map the table at `addr`, parse its SDT header, dispatch on
    // the signature: "FACP" -> Fadt::parse, "APIC" -> Madt::parse,
    // "DSDT" -> find_s5_slp_typ, ...
}
```

`BiosMemory` is the trait the scan and `Rsdp::parse_from` read
through — a kernel implements it over its identity-mapped low
memory; host tests use an in-memory fake.

## Replacing the hardcoded APIC bases

`rustos-interrupts` defaults to `LAPIC_BASE = 0xFEE00000` and
`IOAPIC_BASE = 0xFEC00000`. On hardware where the firmware put the
APICs elsewhere, those writes go to the wrong addresses. The MADT
carries the real ones:

```rust
use rustos_power::Madt;

let madt = Madt::parse(madt_bytes).unwrap();
let bases = madt.apic_bases();
// LocalApic::new(VolatileRegWindow::new(bases.lapic as usize))
// IoApic::new(VolatileRegWindow::new(bases.ioapic_or_default() as usize))
```

`ApicBases::defaults()` returns the hardcoded pair for when no
MADT is available; `ioapic_or_default()` falls back to
`0xFEC00000` when the MADT lists no I/O APIC. The MADT header's
local APIC address is the LAPIC base; the first type-1 entry is the
I/O APIC. Unknown entry types are yielded as `MadtEntry::Unknown`
and skipped, so a table with entries this crate does not decode
still parses.

## Powering off, sleeping, rebooting

```rust
use rustos_power::{Fadt, PowerControl, find_s5_slp_typ, RealPorts};

let fadt = Fadt::parse(fadt_bytes).unwrap();
let mut power = PowerControl::from_fadt(&fadt).unwrap();

// SLP_TYP values come from the DSDT's \_S5 object, or from the
// caller when the DSDT has no usable \_S5.
let slp = find_s5_slp_typ(dsdt_bytes).unwrap();
let power = power.with_s5_slp_typ(slp);

// Power off: writes (SLP_TYP << 10) | SLP_EN to PM1a, then PM1b.
power.poweroff(&mut RealPorts).unwrap();

// Any sleep state with explicit values:
power.sleep(&mut RealPorts, slp).unwrap();

// Reset through the FADT reset register (I/O port or MMIO),
// when the firmware provides one:
power.reboot(&mut RealPorts).unwrap();
```

`PowerControl::from_fadt` prefers the X_ GAS fields (revision 2+)
for the PM1 control blocks and falls back to the legacy 32-bit
ports; it errors when there is no usable PM1a block.
`poweroff` refuses (`NoSlpTyp`) until S5 SLP_TYP values are
supplied — nothing is written in that case. `reboot` returns
`NoResetRegister` on a revision-1 FADT or a zero reset-register
address, and `AddressSpaceUnsupported` for a reset register in any
address space other than system I/O or system memory.

## FADT field offsets

Offsets follow the ACPI specification (verified against the `acpi`
crate's packed layout and the OSDev FADT page): legacy PM1a/b
control blocks at 64 / 68, `Flags` at 112, reset register (GAS) at
116, `RESET_VALUE` at 128, `X_FIRMWARE_CTRL` at 132, `X_DSDT` at
140, `X_PM1a_CNT_BLK` at 172, `X_PM1b_CNT_BLK` at 184. Revision 1
is 116 bytes, revision 2 is 244, revision 5+ is 276. Fields past a
short table's end parse as absent (zero address) rather than
erroring.

## Build / test

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test        # 74 unit tests + 1 doctest, host
cargo build       # no_std library build
cargo +nightly build --target x86_64-unknown-none   # bare-metal build
```

## Limitations

- **Not live-boot-tested.** QEMU is not installed on this VM, so
  the RSDP scan, the poweroff write sequence and the reboot path
  have only been verified against mocks — the writes are asserted
  byte-for-byte, but no real firmware has run them yet. No ACPI
  table from real hardware has been parsed by this crate.
- No full AML interpreter: the `\_S5` scanner only decodes a plain
  `Name "_S5_" Package` of integer elements (`ZeroOp`, `OneOp`,
  `BytePrefix`, `WordPrefix`, `DWordPrefix`). A `\_S5` built by a
  method or with computed elements is reported as malformed, and
  the caller must supply SLP_TYP values instead.
- No real sleep-state wake: `sleep` writes the PM1 control values
  and returns; waking (GPEs, the FACS waking vector, restoring
  device state) is not implemented. S5 poweroff is the only
  sleep-state path with a defined end state, and even that has
  never run on hardware here.
- No S4BIOS, no FACS parsing, no `_S1`–`_S4` objects (only `\_S5`
  is scanned; other states need caller-supplied SLP_TYP values).
- The reset path covers system I/O and system memory only; PCI
  config space, embedded-controller and other address spaces return
  `AddressSpaceUnsupported`.
- `discover_rsdp` scans the EBDA and the BIOS ROM area only — the
  UEFI path depends entirely on the bootloader handing in the
  RSDP address from the EFI configuration table.
- Hardware-reduced ACPI platforms (FADT `HARDWARE_REDUCED_ACPI`
  flag) have no PM1 blocks; `PowerControl::from_fadt` fails on
  them with `NoPm1ControlBlock` — that is correct behaviour, not a
  bug, but the kernel must check for it.
