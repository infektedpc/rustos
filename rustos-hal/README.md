# rustos-hal

The RustOS hardware-abstraction layer: the trait surface the shared
kernel logic calls into, so the x86_64 and riscv64 backends stay
interchangeable. Phase 0 of the RISC-V port (see
`~/workspace/research_notes/rustos-riscv-port/report.md`, §7).

`no_std`, core-only, one dependency (`fdt`, for the devicetree
parser in `src/dtb.rs` — pure Rust, `#![no_std]`, zero dependencies
of its own). It must compile for the host (tests),
`x86_64-unknown-none`, and `riscv64gc-unknown-none-elf`.

## The surface

| Item | What it is |
|---|---|
| `BootHand` | What the firmware hands the kernel (hart/cpu, RAM, ramdisk, console address). Built from `BootInfo` on x86_64, from the DTB pointer in `a1` on riscv64. |
| `Cpu` | Interrupt masking, `halt`, hart/cpu id. |
| `Timer` | `now_ticks` / `set_deadline` / `ticks_per_second` (100 Hz on both arches). |
| `InterruptController` | `init` / `enable_irq` / `claim` / `complete` — the PLIC's handshake shape. |
| `Mmu` | `map` / `unmap` / `switch` / `flush_tlb` over one shared page table. |
| `TrapFrame` | The dispatcher-facing trap frame (pc, syscall number/args/return, fault address). |
| `PhysAddr` / `VirtAddr` / `MapFlags` | Opaque address wrappers + page flags (HAL-owned bit positions, translated per backend). |
| `dtb` | Devicetree parsing (Phase 1): `parse_dtb` reads RAM / UART / PLIC / ISA out of the DTB OpenSBI hands over, host-tested against a synthetic QEMU-`virt` tree. |

## Deviations from the report's §7 sketch

1. **`TrapFrame` is a trait, not a struct.** The dispatcher needs
   one uniform way to read the syscall number/args and write the
   return value; a bare struct cannot provide that without
   arch-specific field access in shared code.
2. **`Mmu::map` returns a `Result`.** The x86 mapper's `map_to`
   already fails (out of frames, already mapped); hiding the failure
   would force the backend to panic instead.
3. **No `Console` trait yet.** The serial console is the first riscv
   driver (Phase 1) and the framebuffer console stays x86-only until
   the virtio-gpu phase; the trait lands with the first backend that
   needs it, not before.
4. **The DTB parse lives here, not in the kernel's riscv64 module.**
   The kernel's riscv64 module only compiles for `riscv64` (no host
   tests there), so the parse — pure byte handling — lives in the
   `dtb` module and is host-tested; the kernel's `boot_hand_from_dtb`
   is a thin wrapper over it.

## What is NOT wired yet (Phase 0 honesty)

- The x86_64 kernel does **not** call through these traits yet:
  its timer tick, PIC/APIC path, and paging glue are the existing
  code, now living under `rustos-kernel/src/arch/x86_64/`. The
  rewire happens per backend in Phases 1–2, when the riscv backend
  exists to call through the same surface. Wiring x86 through the
  HAL with no second backend would be motion without proof.
- The x86 trap frame stays implicit in the IDT/fast-syscall stubs
  until Phase 2/3 makes it explicit; the riscv frame is the
  `sscratch` trapframe (`rustos-kernel/src/arch/riscv64/`).
- `rustos-interrupts`' `PortIo` / `RegWindow` / `Eoi` and
  `rustos-storage`'s `BlockDevice` already do this job for their
  subsystems and are unchanged.

## Backends

- x86_64: `rustos-kernel/src/arch/x86_64/` (GDT, IDT, fast
  `syscall` entry, VGA, serial, paging, AHCI disk, userspace
  loader) — the code as it boots today, relocated, not rewritten.
- riscv64: `rustos-kernel/src/arch/riscv64/` — skeleton only in
  Phase 0 (types compile, trap frame shapes exist). The real trap /
  boot code is Phase 1.

## Tests

`cargo test` — host tests over the mock implementations in
`mock` (`MockTimer`, `MockIrq`, `MockMmu`, `MockTrapFrame`),
including the `sepc += 4` ecall rule as a regression test on the
mock frame. `cargo check --target riscv64gc-unknown-none-elf`
proves the crate cross-builds.
