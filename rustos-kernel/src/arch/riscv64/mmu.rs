//! The Sv39 MMU (Phase 2 of the RISC-V port): one shared
//! identity-mapped table — and, since Phase 9, one root per
//! userspace task.
//!
//! Layout (built by [`init_identity_map`], using
//! `rustos-memory`'s Sv39 PTE helpers):
//!
//! * `root[0]` → one L1 table with 512 2 MiB megapages covering the
//!   low 1 GiB (devices: the test finisher, CLINT, PLIC, UART0, the
//!   virtio slots — R/W, no X, no U).
//! * `root[2]` → one L1 table with `ram_len / 2 MiB` megapages
//!   covering RAM at `0x80000000` (R/W/X, no U) — EXCEPT the
//!   megapages overlapping the userspace slots
//!   ([`layout::USER_RANGES`], Phase 3): those L1 entries stay
//!   invalid until the userspace loader maps 4 KiB user pages
//!   into them, because a 4 KiB map cannot land where a megapage
//!   leaf already sits.
//! * Everything else is unmapped, so a stray access faults loudly
//!   instead of translating to nowhere.
//!
//! The tables are `#[repr(align(4096))]` statics: the heap cannot
//! guarantee 4 KiB alignment, and the tables must exist before the
//! heap does anyway. All kernel mappings carry A|D (accessed /
//! dirty) up front — Sv39 faults on first access to a page whose
//! A bit is clear, and Phase 2 has no A-fault handler to set it
//! (the fault path halts), so lazy A/D would turn every first
//! touch into a fatal fault.
//!
//! `satp` is enabled LAST, after traps / timer / scheduler are
//! wired, with boot lines bracketing it, so a bad mapping localizes
//! instead of looking like a trap or timer failure.
//!
//! ## Phase 9: per-task page tables
//!
//! The shared root above is now the *kernel* root: kernel tasks
//! (idle, workers, secondaries) run under it, and it maps NO user
//! pages at all. Each userspace task gets its own root from
//! [`create_user_root`]:
//!
//! * `root[0]` → the SAME shared device L1 (supervisor-only —
//!   sharing is safe: the table never changes after
//!   `init_identity_map`, and U-mode cannot touch it without the
//!   U bit).
//! * `root[2]` → a per-task COPY of the RAM L1: the kernel
//!   megapage leaves copied verbatim (supervisor-only), the
//!   userspace-slot entries invalid — the loader then maps ONLY
//!   this task's own pages into that copy, so another task's slot
//!   stays unmapped in this root and a cross-task access faults
//!   (page fault, kill only that task) instead of translating.
//! * `root[1]` and the rest stay 0.
//!
//! No trampoline page: the report's sketch (§10) assumes the xv6
//! shape, where the kernel is NOT mapped in the user table and the
//! trap entry must switch `satp` to reach the kernel. RustOS maps
//! the whole kernel supervisor-only into every user root, so the
//! trap entry, the handler, the kernel stacks, the devices, and
//! the heap are all reachable with the user's table still loaded
//! — the trap path is unchanged, and the `satp` reload happens
//! only on the context switch into a task ([`load_task_satp`] in
//! `tasks.rs`, before the register switch — both stacks and all
//! code are mapped in either table, so the switch runs identically
//! under the old or the new root). The trapframe is per-task
//! already (each task's frame lives in its own kernel-stack
//! buffer), so the "per-process trapframe" half of the sketch was
//! already built in Phase 3.
//!
//! Budget: the audited table pool (128 tables) hands out 5 tables
//! per user task (root + RAM L1 copy + ~3 L0 tables for code /
//! stack / heap) — 128 tables cover ~25 user-task loads. Tables
//! are never freed (no reaper yet, like the task stacks): a spawn
//! past the budget fails with `MapFailed`, never a corrupt table.
//! The pool is only spent on per-task roots now — nothing maps
//! into the shared root after Phase 9, so the whole pool is the
//! per-task budget.

use rustos_hal::{MapError, MapFlags, Mmu, PhysAddr, VirtAddr};
use rustos_memory::sv39::{satp_root_pa, satp_sv39, Sv39Mapper, Sv39Table};
use rustos_memory::{SV39_PTE_A, SV39_PTE_D, SV39_PTE_G, SV39_PTE_R, SV39_PTE_W, SV39_PTE_X};

use super::RAM_BASE;

// The table statics and pool live in the audited layer
// (`crate::audited::riscv64`); this module owns the mapping
// policy and flags.

/// Flags for device megapages: readable, writable, global,
/// accessed, dirty — never executable, never userspace.
const DEV_FLAGS: u64 = SV39_PTE_R | SV39_PTE_W | SV39_PTE_G | SV39_PTE_A | SV39_PTE_D;
/// Flags for RAM megapages: as above, plus executable (the kernel
/// runs from RAM).
const RAM_FLAGS: u64 = DEV_FLAGS | SV39_PTE_X;

/// Build the identity map: the two L1 tables plus the root's two
/// pointers. Returns the root table's physical address (== its
/// address: the tables live in the kernel image, identity-mapped).
/// `ram_len` comes from the DTB and is rounded up to whole
/// megapages.
///
/// The userspace carve-out (Phase 3): a RAM megapage overlapping
/// a userspace slot ([`layout::USER_RANGES`]) is NOT mapped here.
/// Its L1 entry stays invalid, so the userspace loader can map
/// 4 KiB user pages (U bit set) into that span later — a 4 KiB
/// map under an existing megapage leaf is refused with
/// `AlreadyMapped`, and a megapage cannot carry the U bit the
/// user pages need anyway. The kernel never touches those VAs
/// except through a user page (with `sstatus.SUM` set), so the
/// holes are invisible to it.
pub fn init_identity_map(ram_len: usize) -> usize {
    crate::audited::riscv64::init_identity_tables(
        ram_len,
        RAM_BASE,
        &super::layout::USER_RANGES,
        DEV_FLAGS,
        RAM_FLAGS,
    )
}

/// The root table's physical address (== its address: the tables
/// live in the kernel image, identity-mapped). This is the shared
/// kernel root — the table kernel tasks run under, and the one
/// [`create_user_root`] copies the RAM L1 from. The userspace
/// loader builds its [`RiscvMmu`] over a per-task root, not this
/// one (Phase 9).
pub fn root_pa() -> usize {
    crate::audited::riscv64::identity_root_pa()
}

/// Write `satp` (MODE Sv39, root PPN) and fence the TLB. The
/// caller prints the bracketing boot lines. After this returns,
/// every access goes through the identity map — the code keeps
/// running because the map is identity, so the next instruction
/// fetch lands at the same address it would have without the MMU.
pub fn enable(root_pa: usize) {
    load_satp(root_pa);
}

/// Write a raw `satp` value and fence the TLB. The loader uses
/// this to restore the previously-loaded table after its
/// temporary switch into a new task's root (it saved the raw
/// value with [`read_satp`], not a root address).
pub fn load_satp_value(satp: usize) {
    crate::audited::riscv64::load_satp_value(satp);
}

/// Write `satp` for the root table at `root_pa` (MODE Sv39) and
/// fence the TLB. The switch path calls this before the register
/// switch into a task — the incoming task's root (a user task) or
/// the shared kernel root (a kernel task). The fence is load-
/// bearing: without ASIDs, a stale TLB entry from the outgoing
/// task's table could translate an address the incoming task must
/// fault on.
pub fn load_satp(root_pa: usize) {
    load_satp_value(satp_sv39(root_pa));
}

/// Read the current `satp` value (MODE + ASID + root PPN). The
/// loader saves it before its temporary switch into a new task's
/// root and restores it with [`load_satp_value`].
pub fn read_satp() -> usize {
    crate::audited::riscv64::read_satp()
}

/// The root physical address behind a `satp` value (the inverse
/// of the MODE/PPN encoding in [`load_satp`]).
pub fn satp_value_root_pa(satp: usize) -> usize {
    satp_root_pa(satp)
}

/// Build one userspace task's Sv39 root table (Phase 9): a root
/// whose `root[0]` points at the shared device L1 and whose
/// `root[2]` points at a per-task COPY of the RAM L1 — the kernel
/// megapage leaves copied verbatim (supervisor-only), the
/// userspace-slot entries invalid, ready for the loader to map
/// ONLY this task's own pages into. Returns the root's physical
/// address (== its address: the tables live in the kernel image,
/// identity-mapped), or `None` when the table pool is empty.
///
/// Must run after [`init_identity_map`] (the RAM L1 copy is
/// copied from it) and before the task is ever switched to. The
/// tables are never freed — see the module docs for the budget.
pub fn create_user_root() -> Option<usize> {
    crate::audited::riscv64::create_user_root_tables()
}

/// Translate a HAL [`MapFlags`] to Sv39 PTE bits. A|D are always
/// set (see the module docs): the kernel never uses lazy accessed /
/// dirty tracking.
fn hal_flags_to_sv39(flags: MapFlags) -> u64 {
    let mut bits = SV39_PTE_A | SV39_PTE_D;
    if flags.contains(MapFlags::READ) {
        bits |= SV39_PTE_R;
    }
    if flags.contains(MapFlags::WRITE) {
        bits |= SV39_PTE_W;
    }
    if flags.contains(MapFlags::EXECUTE) {
        bits |= SV39_PTE_X;
    }
    if flags.contains(MapFlags::USER) {
        bits |= rustos_memory::SV39_PTE_U;
    }
    if flags.contains(MapFlags::GLOBAL) {
        bits |= SV39_PTE_G;
    }
    bits
}

/// The riscv64 [`Mmu`] implementation: an Sv39 table rooted at
/// `root` — the shared kernel root for the boot-time identity map,
/// or one task's own root for the loader (Phase 9). `map`
/// allocates its intermediate tables from the audited
/// static pool; the mapper only ever walks the table it was
/// built over, so mapping into a not-yet-loaded per-task root
/// never touches the live table.
pub struct RiscvMmu {
    root: *mut Sv39Table,
}

impl RiscvMmu {
    /// An MMU over the table at `root_pa` (the identity map's root
    /// after [`init_identity_map`]).
    pub fn new(root_pa: usize) -> Self {
        Self {
            root: root_pa as *mut Sv39Table,
        }
    }

    /// Hand out one zeroed L0 table from the audited static pool,
    /// or `None` when the pool is empty.
    fn alloc_table() -> Option<*mut Sv39Table> {
        crate::audited::riscv64::alloc_map_table()
    }
}

impl Mmu for RiscvMmu {
    fn map(&mut self, va: VirtAddr, pa: PhysAddr, flags: MapFlags) -> Result<(), MapError> {
        // The HAL and `rustos-memory` both define `PhysAddr` /
        // `VirtAddr` — distinct newtypes (hal: `usize`, memory:
        // `u64`). Convert at the boundary; the walker speaks
        // memory's.
        let va = rustos_memory::VirtAddr::new(va.as_usize() as u64);
        let pa = rustos_memory::PhysAddr::new(pa.as_usize() as u64);
        let mut mapper = Sv39Mapper::from_root(self.root);
        mapper
            .map(va, pa, hal_flags_to_sv39(flags), &mut || Self::alloc_table())
            .map_err(|e| match e {
                rustos_memory::Sv39MapError::AlreadyMapped => MapError::AlreadyMapped,
                _ => MapError::OutOfFrames,
            })
    }

    fn unmap(&mut self, va: VirtAddr) {
        let va = rustos_memory::VirtAddr::new(va.as_usize() as u64);
        let mut mapper = Sv39Mapper::from_root(self.root);
        let _ = mapper.unmap(va);
    }

    fn switch(&mut self, root: PhysAddr) {
        enable(root.as_usize());
    }

    fn flush_tlb(&mut self) {
        crate::audited::riscv64::flush_tlb();
    }
}
