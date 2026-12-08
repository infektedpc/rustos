//! `rustos-hal` — the RustOS hardware-abstraction layer (Phase 0 of
//! the RISC-V port).
//!
//! The HAL is the line the port draws through the tree: everything
//! above it (the syscall dispatcher, the scheduler policy, the IPC
//! mailboxes, the filesystem, the ELF loader) compiles for both
//! targets unchanged, and everything below it is small, replaceable,
//! and host-testable where possible. This crate holds only the
//! *traits and shared types* — no hardware access itself. The
//! backends live in the kernel (`src/arch/x86_64/` today,
//! `src/arch/riscv64/` from Phase 1 on).
//!
//! The surface follows the scoping report (§7,
//! `research_notes/rustos-riscv-port/report.md`) with three
//! deliberate deviations, each recorded where it happens:
//!
//! 1. `TrapFrame` is a **trait**, not a struct: the dispatcher needs
//!    one uniform way to read the syscall number and arguments and
//!    to write the return value, and a bare struct cannot provide
//!    that without arch-specific field access in shared code.
//! 2. `Mmu::map` returns a `Result`: the x86 mapper's `map_to`
//!    already fails (out of frames, already mapped), and hiding the
//!    failure would force the backend to panic instead.
//! 3. There is no `Console` trait yet: the serial console is the
//!    first riscv driver (Phase 1) and the framebuffer console stays
//!    x86-only until the virtio-gpu phase; the trait lands with the
//!    first backend that needs it, not before.
//! 4. The DTB parse lives here (the [`dtb`] module), not in the
//!    kernel's riscv64 module: the parse is pure byte handling, and
//!    the kernel's riscv64 module only compiles for `riscv64` —
//!    there is no riscv test harness to run host tests under — so
//!    a parser there could only be proven on the box. The kernel's
//!    `boot_hand_from_dtb` is a thin wrapper over [`dtb::parse_dtb`].
//!
//! Two existing traits already do this job and need no change in
//! shape: `rustos-storage`'s `BlockDevice` (AHCI today, VirtIO-blk
//! tomorrow) and `rustos-interrupts`' `PortIo` / `RegWindow` / `Eoi`
//! (the PLIC plugs into `RegWindow` + `Eoi` directly).
//!
//! `no_std`, core-only, one dependency (`fdt`, for the devicetree
//! parser in [`dtb`] — pure Rust, `#![no_std]`, zero dependencies
//! of its own). This crate must compile for the host (tests),
//! `x86_64-unknown-none`, and `riscv64gc-unknown-none-elf`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

/// Devicetree parsing (Phase 1): the values the riscv64 kernel
/// reads out of the DTB OpenSBI hands over in `a1`.
///
/// Gated to `test` or `riscv64`: the DTB is the riscv boot
/// handoff — the x86_64 kernel never reads one, and compiling the
/// module for `x86_64-unknown-none` leaked six orphaned `core`
/// generic instantiations for `fdt` types into the x86 kernel's
/// `.text` (reachable from nothing, but shifting the entry from
/// 0x5645b0 to 0x5648e0 on a relocation-only change). The host
/// tests still run it (`cfg(test)`), and the riscv64 kernel still
/// gets it (`target_arch = "riscv64"`).
#[cfg(any(test, target_arch = "riscv64"))]
pub mod dtb;

/// A physical address: an opaque wrapper so a bare `usize` can never
/// be silently passed where a physical address is meant (or the
/// reverse). `usize`-wide on every target RustOS runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysAddr(pub usize);

impl PhysAddr {
    /// The zero address (no frame / unmapped).
    pub const fn zero() -> Self {
        Self(0)
    }

    /// The raw address.
    pub const fn as_usize(self) -> usize {
        self.0
    }

    /// Align down to a 4 KiB page boundary.
    pub const fn page_aligned(self) -> Self {
        Self(self.0 & !0xfff)
    }

    /// True when this address is 4 KiB aligned.
    pub const fn is_page_aligned(self) -> bool {
        self.0 & 0xfff == 0
    }
}

/// A virtual address: the same opaque wrapper, so the two address
/// spaces cannot be mixed up at a call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VirtAddr(pub usize);

impl VirtAddr {
    /// The zero address.
    pub const fn zero() -> Self {
        Self(0)
    }

    /// The raw address.
    pub const fn as_usize(self) -> usize {
        self.0
    }

    /// Align down to a 4 KiB page boundary.
    pub const fn page_aligned(self) -> Self {
        Self(self.0 & !0xfff)
    }

    /// True when this address is 4 KiB aligned.
    pub const fn is_page_aligned(self) -> bool {
        self.0 & 0xfff == 0
    }
}

/// Page-table entry flags, shared by both paging schemes. The bit
/// positions are the HAL's own (they are *not* the x86 PTE bits and
/// *not* the Sv39 PTE bits — each backend translates them when it
/// writes the entry). Hand-rolled: `bitflags` would be a dependency
/// for eight constants.
///
/// x86 note: `EXECUTE` clear means NX set; `USER` clear means a
/// supervisor-only page; `GLOBAL` maps to the x86 G bit / the Sv39
/// G bit. `ACCESSED` / `DIRTY` are what the walker sets on first
/// use; a backend may leave them clear and let the hardware set
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MapFlags(pub u8);

impl MapFlags {
    /// Readable (x86 P / Sv39 R).
    pub const READ: Self = Self(1 << 0);
    /// Writable (x86 RW / Sv39 W).
    pub const WRITE: Self = Self(1 << 1);
    /// Executable (x86 NX-clear / Sv39 X).
    pub const EXECUTE: Self = Self(1 << 2);
    /// Accessible from userspace (x86 U / Sv39 U).
    pub const USER: Self = Self(1 << 3);
    /// Global: not flushed on a TLB flush of one address space
    /// (x86 G / Sv39 G). Kernel pages only.
    pub const GLOBAL: Self = Self(1 << 4);
    /// Already accessed (x86 A / Sv39 A).
    pub const ACCESSED: Self = Self(1 << 5);
    /// Already written (x86 D / Sv39 D).
    pub const DIRTY: Self = Self(1 << 6);

    /// No flags.
    pub const EMPTY: Self = Self(0);

    /// True when `other`'s bits are all set in this value.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// This value with `other`'s bits set.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// This value with `other`'s bits cleared.
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// What the firmware hands the kernel, in arch-independent form.
///
/// On x86_64 this is built from the bootloader's `BootInfo`
/// (`memory_regions` for the frame allocator, `ramdisk_addr` /
/// `ramdisk_len` for the Batch 14 ramdisk, the framebuffer for
/// Batch 10). On RISC-V it is built from the DTB pointer OpenSBI
/// hands over in `a1` (the `memory` node for RAM, the UART address
/// for the console) — see the report §2. Either way the shared
/// kernel logic reads this struct, never the firmware's own types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootHand {
    /// Hart id (riscv `a0`) / cpu id (x86: LAPIC id, 0 on the
    /// single-cpu boot). RustOS is single-hart / single-cpu today.
    pub hart_or_cpu: usize,
    /// Base of usable RAM.
    pub ram_base: usize,
    /// Length of usable RAM, in bytes.
    pub ram_len: usize,
    /// The ramdisk, if the firmware handed one over: (address,
    /// length). On x86_64 this is the ESP `ramdisk` file; on
    /// RISC-V it is the embedded ramdisk section (Phase 1) or
    /// `None` until VirtIO-blk exists (Phase 5).
    pub ramdisk: Option<(usize, usize)>,
    /// Address of the serial console (x86: the COM1 I/O port
    /// `0x3F8`; riscv: the UART0 MMIO base `0x10000000`).
    pub console_addr: usize,
}

impl BootHand {
    /// Build the handoff. `const` so a backend can build it in a
    /// `static` before any allocation exists.
    pub const fn new(
        hart_or_cpu: usize,
        ram_base: usize,
        ram_len: usize,
        ramdisk: Option<(usize, usize)>,
        console_addr: usize,
    ) -> Self {
        Self {
            hart_or_cpu,
            ram_base,
            ram_len,
            ramdisk,
            console_addr,
        }
    }

    /// End of usable RAM (one past the last byte).
    pub const fn ram_end(self) -> usize {
        self.ram_base + self.ram_len
    }

    /// True when a ramdisk was handed over.
    pub const fn has_ramdisk(self) -> bool {
        self.ramdisk.is_some()
    }
}

/// The CPU itself: interrupt masking, halting, and identity.
/// Implemented per arch (x86_64: `cli`/`sti`/`hlt`/LAPIC id;
/// riscv64: `sstatus.SIE`/`wfi`/hart id in `a0`).
///
/// The Batch 12 lesson applies to every implementation: never hold
/// arch state (GS base on x86, `sscratch` on riscv) across a call
/// that can suspend the task.
pub trait Cpu {
    /// True when interrupts are currently enabled for this hart/cpu.
    fn interrupts_enabled() -> bool;
    /// Disable interrupts. Nesting is the caller's problem: the
    /// kernel's `IrqGuard` pairs disable/enable.
    fn disable_interrupts();
    /// Enable interrupts.
    fn enable_interrupts();
    /// Halt the CPU until the next interrupt, forever. `wfi` on
    /// riscv returns on an interrupt, so the riscv backend loops
    /// it; `hlt` on x86 does the same job in one instruction.
    fn halt() -> !;
    /// This hart/cpu's id.
    fn hart_id() -> usize;
}

/// The timer: the scheduler tick source.
///
/// Both arches tick at 100 Hz today (the `uptime` syscall counts
/// 10 ms ticks). The backend re-arms on every tick, exactly like
/// the PIT/APIC path does now: `set_deadline(now + period)`.
///
/// Two unit schemes exist, and each backend picks ONE and documents
/// it — the trait only requires `now_ticks` and `ticks_per_second`
/// to agree with each other:
/// * **Normalized** (the mock, and x86's PIT view): `now_ticks`
///   counts 100 Hz ticks, `ticks_per_second` is 100, and the
///   re-arm period is 1.
/// * **Raw** (the riscv backend, Phase 2): `now_ticks` is the raw
///   `time` CSR, `ticks_per_second` is the platform timebase
///   (10 MHz on QEMU `virt`, from the DTB's `timebase-frequency`),
///   and the re-arm period is `timebase / 100`.
///
/// riscv note (report §4): the Sstc path writes the `stimecmp`
/// CSR directly; the fallback calls SBI TIME `set_timer`. Either
/// way the kernel sees this trait, not the mechanism.
pub trait Timer {
    /// Current time, in ticks since boot. The unit is the timer's
    /// own: `ticks_per_second` converts it.
    fn now_ticks() -> u64;
    /// Program the next timer interrupt at `deadline` (same units
    /// as `now_ticks`). The interrupt fires when `now_ticks()` reaches
    /// it; the handler re-arms for the next tick.
    fn set_deadline(deadline: u64);
    /// Ticks per second: 100 for a normalized backend, the
    /// platform timebase for a raw backend (see the trait docs).
    fn ticks_per_second() -> u64;
}

/// The external-interrupt controller: the PLIC on riscv, the
/// PIC/APIC pair on x86.
///
/// The claim/complete handshake is the PLIC's shape, and the x86
/// side maps onto it loosely (read the pending vector, EOI it) —
/// the trait is written for the PLIC because that is the controller
/// the port is adding, and the x86 backend keeps its existing
/// PIC/APIC path until Phase 2 rewires it (see the README).
pub trait InterruptController {
    /// Initialise the controller (priorities, enables, threshold).
    fn init(&mut self);
    /// Unmask one interrupt line.
    fn enable_irq(&mut self, irq: u32);
    /// Claim the highest-priority pending interrupt, if any.
    /// Claiming marks it in-service; the handler must call
    /// `complete` with the same number when done.
    fn claim(&mut self) -> Option<u32>;
    /// Mark `irq` serviced (the PLIC's complete register / the
    /// APIC's EOI). Completing an irq that was never claimed is a
    /// backend bug and must be ignored, never panic.
    fn complete(&mut self, irq: u32);
}

/// The MMU: one shared page table today (there is no live per-task
/// CR3/`satp` switch — a known limit on both arches). Per-process
/// address spaces are a later batch on both arches at once, not a
/// port prerequisite (report §5).
pub trait Mmu {
    /// Map one 4 KiB page: virtual `va` to physical `pa` with
    /// `flags`. Allocates intermediate tables as needed.
    fn map(&mut self, va: VirtAddr, pa: PhysAddr, flags: MapFlags) -> Result<(), MapError>;
    /// Unmap one 4 KiB page. Unmapping an unmapped page is a no-op.
    fn unmap(&mut self, va: VirtAddr);
    /// Switch to the page table whose root is `root` (x86: write
    /// CR3; riscv: write `satp` with MODE Sv39). Flushes the TLB
    /// for the switch.
    fn switch(&mut self, root: PhysAddr);
    /// Flush the whole TLB (x86: CR3 reload; riscv: `sfence.vma`).
    fn flush_tlb(&mut self);
}

/// Why a mapping failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// No frame left for an intermediate table.
    OutOfFrames,
    /// The page is already mapped with different flags.
    AlreadyMapped,
}

/// The trap frame: the register save layout, as the shared
/// dispatcher sees it.
///
/// This is a **trait**, not a struct (deviation from the report's
/// §7 sketch, which shows a struct): the dispatcher needs one
/// uniform way to read the syscall number and arguments and to
/// write the return value, and a bare struct cannot provide that
/// without arch-specific field access in shared code. Each backend
/// defines its own concrete frame (`x86`'s stays implicit in the
/// IDT/fast-syscall stubs until Phase 2/3 makes it explicit;
/// riscv's is the `sscratch` trapframe) and implements this trait
/// over it.
///
/// The register sets differ — x86's frame carries `rax`/`rdi`/
/// `rsi`/`rdx`/`r10`/`r8`/`r9`/`rip`, riscv's carries
/// `a0`–`a7`/`sepc` — but the *roles* are the same, and those roles
/// are what this trait names.
pub trait TrapFrame {
    /// The faulting/interrupted program counter (`rip` on x86,
    /// `sepc` on riscv).
    fn pc(&self) -> usize;
    /// Set the program counter. The riscv `ecall` handler must
    /// advance it by 4 before `sret`, or the program re-executes
    /// the syscall forever (the riscv version of the x86 `sysretq`
    /// foot-gun — it gets a regression test the same way).
    fn set_pc(&mut self, pc: usize);
    /// The syscall number (`rax` on x86, `a7` on riscv).
    fn syscall_number(&self) -> usize;
    /// Syscall argument `i` (0–5): `rdi`/`rsi`/`rdx`/`r10`/`r8`/`r9`
    /// on x86, `a0`–`a5` on riscv.
    fn syscall_arg(&self, i: usize) -> usize;
    /// Write the syscall return value (`rax` on x86, `a0` on
    /// riscv).
    fn set_syscall_return(&mut self, value: usize);
    /// The faulting address for a page fault (`cr2` on x86, `stval`
    /// on riscv). Meaningless for any other trap; backends return
    /// 0 there.
    fn fault_address(&self) -> usize;
}

// ---------------------------------------------------------------------
// Mock implementations (host tests only)
// ---------------------------------------------------------------------

/// Host-test doubles for the HAL traits. These live in the crate
/// (not in `#[cfg(test)]`) so a backend's host tests can reuse
/// them; they use no hardware and no `std`.
pub mod mock {
    use super::*;

    /// A CPU that never halts for real: `halt` is not implemented
    /// (a test that calls it would hang) — the flag and the hart id
    /// are what the tests drive.
    #[derive(Debug, Default)]
    pub struct MockCpu {
        /// Whether interrupts are currently enabled.
        pub interrupts_on: bool,
        /// This mock's hart/cpu id.
        pub hart: usize,
    }

    impl MockCpu {
        /// A new mock CPU: interrupts on, hart 0.
        pub const fn new(hart: usize) -> Self {
            Self {
                interrupts_on: true,
                hart,
            }
        }
    }

    /// A timer backed by a counter the test advances by hand.
    #[derive(Debug, Default)]
    pub struct MockTimer {
        /// Current tick count.
        pub now: u64,
        /// The programmed deadline, if any.
        pub deadline: Option<u64>,
    }

    impl MockTimer {
        /// A new mock timer at tick 0 with no deadline.
        pub const fn new() -> Self {
            Self {
                now: 0,
                deadline: None,
            }
        }

        /// Advance the clock by `ticks` (what the hardware would do
        /// between interrupts).
        pub fn advance(&mut self, ticks: u64) {
            self.now += ticks;
        }

        /// Program the deadline (the stateful half of the `Timer`
        /// trait's `set_deadline`: the trait method is an associated
        /// function with no `self`, so the mock keeps its state here
        /// and the trait impl exists only so generic code over
        /// `Timer` compiles in tests).
        pub fn set_deadline_at(&mut self, deadline: u64) {
            self.deadline = Some(deadline);
        }

        /// True when the deadline has been reached.
        pub fn deadline_reached(&self) -> bool {
            matches!(self.deadline, Some(d) if self.now >= d)
        }
    }

    impl Timer for MockTimer {
        fn now_ticks() -> u64 {
            // The trait's methods are associated (no `self`): a mock
            // cannot hold state through them. The stateful side of
            // the mock is `now` / `deadline` / `advance` above, and
            // the `Timer` impl exists so generic code over `Timer`
            // compiles in tests. Real backends keep their state in
            // hardware registers, not in a struct.
            0
        }

        fn set_deadline(_deadline: u64) {}

        fn ticks_per_second() -> u64 {
            100
        }
    }

    /// An interrupt controller backed by a small pending queue:
    /// `claim` returns the lowest-numbered pending irq (the PLIC
    /// returns the highest-*priority* one; the mock's fixed order
    /// is enough to test the handshake), `complete` removes it
    /// from the in-service set.
    #[derive(Debug, Default)]
    pub struct MockIrq {
        /// Pending irq numbers, in arrival order.
        pub pending: [Option<u32>; 8],
        /// Irqs currently claimed (in service).
        pub in_service: [Option<u32>; 8],
        /// Enabled irq numbers.
        pub enabled: [Option<u32>; 8],
        /// Whether `init` ran.
        pub initialised: bool,
    }

    impl MockIrq {
        /// A new mock controller: nothing pending, nothing enabled.
        pub const fn new() -> Self {
            Self {
                pending: [None; 8],
                in_service: [None; 8],
                enabled: [None; 8],
                initialised: false,
            }
        }

        /// Inject a pending interrupt (what the hardware would do).
        /// Returns false when the queue is full.
        pub fn inject(&mut self, irq: u32) -> bool {
            for slot in self.pending.iter_mut() {
                if slot.is_none() {
                    *slot = Some(irq);
                    return true;
                }
            }
            false
        }

        fn is_enabled(&self, irq: u32) -> bool {
            self.enabled.contains(&Some(irq))
        }
    }

    impl InterruptController for MockIrq {
        fn init(&mut self) {
            self.initialised = true;
        }

        fn enable_irq(&mut self, irq: u32) {
            for slot in self.enabled.iter_mut() {
                if slot.is_none() {
                    *slot = Some(irq);
                    return;
                }
            }
        }

        fn claim(&mut self) -> Option<u32> {
            // Lowest-numbered enabled pending irq, first slot first.
            let mut best: Option<(usize, u32)> = None;
            for (i, slot) in self.pending.iter().enumerate() {
                if let Some(irq) = slot {
                    if self.is_enabled(*irq) {
                        match best {
                            None => best = Some((i, *irq)),
                            Some((_, b)) if *irq < b => best = Some((i, *irq)),
                            _ => {}
                        }
                    }
                }
            }
            let (i, irq) = best?;
            self.pending[i] = None;
            for slot in self.in_service.iter_mut() {
                if slot.is_none() {
                    *slot = Some(irq);
                    break;
                }
            }
            Some(irq)
        }

        fn complete(&mut self, irq: u32) {
            for slot in self.in_service.iter_mut() {
                if *slot == Some(irq) {
                    *slot = None;
                    return;
                }
            }
            // Completing an irq that was never claimed: ignore, never
            // panic (the trait contract).
        }
    }

    /// An MMU backed by a fixed table of recorded mappings: enough
    /// to prove the shared logic calls map/unmap/switch/flush in
    /// the right order, not a real page-table walk (that is the
    /// backend's job, and its tests).
    #[derive(Debug)]
    pub struct MockMmu {
        /// Recorded mappings: (va, pa, flags).
        pub mappings: [(usize, usize, MapFlags); 16],
        /// How many slots are used.
        pub len: usize,
        /// The current root (last `switch` argument).
        pub root: Option<PhysAddr>,
        /// How many times the TLB was flushed.
        pub flushes: usize,
        /// Fail the next `map` with `OutOfFrames` (test hook).
        pub fail_next_map: bool,
    }

    impl Default for MockMmu {
        fn default() -> Self {
            Self {
                mappings: [(0, 0, MapFlags::EMPTY); 16],
                len: 0,
                root: None,
                flushes: 0,
                fail_next_map: false,
            }
        }
    }

    impl MockMmu {
        /// A new mock MMU: no mappings, no root, no flushes.
        pub fn new() -> Self {
            Self::default()
        }

        /// True when `va` is currently mapped.
        pub fn is_mapped(&self, va: usize) -> bool {
            self.mappings[..self.len].iter().any(|(v, _, _)| *v == va)
        }
    }

    impl Mmu for MockMmu {
        fn map(&mut self, va: VirtAddr, pa: PhysAddr, flags: MapFlags) -> Result<(), MapError> {
            if self.fail_next_map {
                self.fail_next_map = false;
                return Err(MapError::OutOfFrames);
            }
            if self.is_mapped(va.as_usize()) {
                return Err(MapError::AlreadyMapped);
            }
            if self.len >= self.mappings.len() {
                return Err(MapError::OutOfFrames);
            }
            self.mappings[self.len] = (va.as_usize(), pa.as_usize(), flags);
            self.len += 1;
            Ok(())
        }

        fn unmap(&mut self, va: VirtAddr) {
            if let Some(i) = self.mappings[..self.len]
                .iter()
                .position(|(v, _, _)| *v == va.as_usize())
            {
                self.mappings.copy_within(i + 1..self.len, i);
                self.len -= 1;
            }
            // Unmapping an unmapped page is a no-op (trait contract).
        }

        fn switch(&mut self, root: PhysAddr) {
            self.root = Some(root);
            self.flushes += 1;
        }

        fn flush_tlb(&mut self) {
            self.flushes += 1;
        }
    }

    /// A trap frame backed by a plain register array: `a0`–`a7` in
    /// slots 0–7 (riscv roles), `sepc` and `stval` alongside. The
    /// mock proves the *dispatcher-facing* semantics — the syscall
    /// number comes from slot 7, args from slots 0–5, the return
    /// goes back into slot 0, and `pc` advances by 4 on an `ecall`
    /// — without any riscv hardware.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct MockTrapFrame {
        /// Argument / return registers (`a0`–`a7` on riscv).
        pub regs: [usize; 8],
        /// Program counter (`sepc` on riscv).
        pub pc: usize,
        /// Fault address (`stval` on riscv).
        pub stval: usize,
    }

    impl MockTrapFrame {
        /// A new frame: all registers zero, pc at `pc`.
        pub const fn new(pc: usize) -> Self {
            Self {
                regs: [0; 8],
                pc,
                stval: 0,
            }
        }
    }

    impl TrapFrame for MockTrapFrame {
        fn pc(&self) -> usize {
            self.pc
        }

        fn set_pc(&mut self, pc: usize) {
            self.pc = pc;
        }

        fn syscall_number(&self) -> usize {
            self.regs[7]
        }

        fn syscall_arg(&self, i: usize) -> usize {
            self.regs.get(i).copied().unwrap_or(0)
        }

        fn set_syscall_return(&mut self, value: usize) {
            self.regs[0] = value;
        }

        fn fault_address(&self) -> usize {
            self.stval
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::{MockIrq, MockMmu, MockTimer, MockTrapFrame};
    use super::*;

    #[test]
    fn boot_hand_construction() {
        // The x86 shape: COM1 at 0x3F8, ramdisk handed over.
        let hand = BootHand::new(0, 0x100000, 512 * 1024 * 1024, Some((0x200000, 1024 * 1024)), 0x3F8);
        assert_eq!(hand.hart_or_cpu, 0);
        assert_eq!(hand.ram_base, 0x100000);
        assert_eq!(hand.ram_end(), 0x100000 + 512 * 1024 * 1024);
        assert!(hand.has_ramdisk());
        assert_eq!(hand.ramdisk, Some((0x200000, 1024 * 1024)));
        assert_eq!(hand.console_addr, 0x3F8);
        // The riscv shape: hart 0, RAM at 0x80000000, UART0 MMIO,
        // no ramdisk until Phase 1 embeds one.
        let riscv = BootHand::new(0, 0x8000_0000, 512 * 1024 * 1024, None, 0x1000_0000);
        assert_eq!(riscv.ram_base, 0x8000_0000);
        assert!(!riscv.has_ramdisk());
        assert_eq!(riscv.console_addr, 0x1000_0000);
    }

    #[test]
    fn map_flags_compose() {
        let rw = MapFlags::READ.with(MapFlags::WRITE);
        assert!(rw.contains(MapFlags::READ));
        assert!(rw.contains(MapFlags::WRITE));
        assert!(!rw.contains(MapFlags::EXECUTE));
        let user = rw.with(MapFlags::USER);
        assert!(user.contains(MapFlags::USER));
        assert!(!user.without(MapFlags::USER).contains(MapFlags::USER));
        assert_eq!(MapFlags::EMPTY, MapFlags(0));
    }

    #[test]
    fn phys_and_virt_addr_alignment() {
        assert!(PhysAddr(0x1000).is_page_aligned());
        assert!(!PhysAddr(0x1001).is_page_aligned());
        assert_eq!(PhysAddr(0x1234).page_aligned().as_usize(), 0x1000);
        assert_eq!(VirtAddr(0x400000).page_aligned().as_usize(), 0x400000);
        // The two address types share a representation but are
        // distinct types: a PhysAddr never implicitly becomes a
        // VirtAddr (and vice versa) at a call site.
        let _pa: PhysAddr = PhysAddr(0x1000);
        let _va: VirtAddr = VirtAddr(0x1000);
    }

    #[test]
    fn timer_ticks_per_second_is_100_hz() {
        assert_eq!(MockTimer::ticks_per_second(), 100);
        // The re-arm pattern the kernel uses on every tick: the
        // deadline moves one period ahead of now.
        let mut t = MockTimer::new();
        t.advance(10);
        assert_eq!(t.now, 10);
        assert!(!t.deadline_reached());
        t.set_deadline_at(20);
        assert!(!t.deadline_reached());
        t.advance(10);
        assert!(t.deadline_reached());
        // The re-arm pattern the kernel uses on every tick: the
        // deadline moves one period (one 10 ms tick at 100 Hz) ahead.
        let period = MockTimer::ticks_per_second() / 100;
        assert_eq!(period, 1);
    }

    #[test]
    fn irq_claim_complete_handshake() {
        let mut irq = MockIrq::new();
        irq.init();
        assert!(irq.initialised);
        irq.enable_irq(10); // UART
        irq.enable_irq(1); // virtio
        assert!(irq.inject(10));
        assert!(irq.inject(1));
        // Lowest-numbered enabled pending irq claims first.
        assert_eq!(irq.claim(), Some(1));
        assert_eq!(irq.claim(), Some(10));
        assert_eq!(irq.claim(), None);
        irq.complete(1);
        irq.complete(10);
        // Completing an irq that was never claimed is ignored.
        irq.complete(99);
        assert_eq!(irq.claim(), None);
        // A disabled irq never claims, even when pending.
        let mut irq2 = MockIrq::new();
        irq2.init();
        assert!(irq2.inject(5));
        assert_eq!(irq2.claim(), None);
    }

    #[test]
    fn mmu_map_unmap_switch_flush() {
        let mut mmu = MockMmu::new();
        let flags = MapFlags::READ.with(MapFlags::WRITE).with(MapFlags::USER);
        mmu.map(VirtAddr(0x400000), PhysAddr(0x100000), flags).unwrap();
        assert!(mmu.is_mapped(0x400000));
        // Mapping the same page twice fails.
        assert_eq!(
            mmu.map(VirtAddr(0x400000), PhysAddr(0x100000), flags),
            Err(MapError::AlreadyMapped)
        );
        // Out-of-frames surfaces instead of panicking.
        mmu.fail_next_map = true;
        assert_eq!(
            mmu.map(VirtAddr(0x401000), PhysAddr(0x101000), flags),
            Err(MapError::OutOfFrames)
        );
        mmu.unmap(VirtAddr(0x400000));
        assert!(!mmu.is_mapped(0x400000));
        // Unmapping an unmapped page is a no-op.
        mmu.unmap(VirtAddr(0x400000));
        mmu.switch(PhysAddr(0x200000));
        assert_eq!(mmu.root, Some(PhysAddr(0x200000)));
        assert_eq!(mmu.flushes, 1);
        mmu.flush_tlb();
        assert_eq!(mmu.flushes, 2);
    }

    #[test]
    fn trap_frame_ecall_semantics() {
        // hello issues write(1, ...) on riscv: a7 = 1, a0 = 1,
        // a1 = buf, a2 = len; sepc points AT the ecall.
        let mut frame = MockTrapFrame::new(0x400100);
        frame.regs[7] = 1; // a7 = write
        frame.regs[0] = 1; // a0 = fd
        frame.regs[1] = 0x400200; // a1 = buf
        frame.regs[2] = 13; // a2 = len
        assert_eq!(frame.syscall_number(), 1);
        assert_eq!(frame.syscall_arg(0), 1);
        assert_eq!(frame.syscall_arg(1), 0x400200);
        assert_eq!(frame.syscall_arg(2), 13);
        assert_eq!(frame.pc(), 0x400100);
        // The handler advances sepc by 4 before sret, or the
        // program re-executes the syscall forever (report §3).
        frame.set_pc(frame.pc() + 4);
        assert_eq!(frame.pc(), 0x400104);
        // The return value goes back in a0.
        frame.set_syscall_return(13);
        assert_eq!(frame.regs[0], 13);
        // A page fault reports its address through stval.
        frame.stval = 0xdead000;
        assert_eq!(frame.fault_address(), 0xdead000);
    }
}
