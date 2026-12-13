//! Audited riscv64 operations: CSRs, SBI, trap frames, the Sv39
//! table statics, linker-symbol heap bounds, and entry-symbol
//! addresses.
//!
//! This file also compiles in host tests, where the riscv task and
//! trap modules are driven as twins. Hardware instructions are
//! therefore `cfg(target_arch = "riscv64")`; the host versions of
//! the few helpers the twins call are the same no-op/spin behaviour
//! the call sites previously spelled out inline.

#[cfg(target_arch = "riscv64")]
use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(target_arch = "riscv64")]
use linked_list_allocator::LockedHeap;
#[cfg(target_arch = "riscv64")]
use rustos_memory::sv39::{pte_new, Sv39Table};
#[cfg(target_arch = "riscv64")]
use rustos_scheduler::Context;

use crate::arch::riscv64::frame::RiscvTrapFrame;
use crate::arch::riscv64::smp::MAX_HARTS;

// ---------------------------------------------------------------------
// CPU registers and instructions
// ---------------------------------------------------------------------

/// Record the hart id in `tp`, where per-hart code reads it.
#[cfg(target_arch = "riscv64")]
pub(crate) fn set_tp(hart_id: usize) {
    // SAFETY: `tp` is the kernel's per-hart id register by
    // convention; this runs on the hart being recorded, before
    // traps or task switches can read a stale value.
    unsafe { core::arch::asm!("mv tp, {}", in(reg) hart_id) }
}

/// Read the hart id from `tp`.
#[cfg(target_arch = "riscv64")]
pub(crate) fn read_tp() -> usize {
    let tp: usize;
    // SAFETY: reading `tp` has no side effects; `set_tp` and the
    // trap/switch paths maintain it as the current hart id.
    unsafe { core::arch::asm!("mv {}, tp", out(reg) tp) }
    tp
}

/// Read `sstatus`.
#[cfg(target_arch = "riscv64")]
pub(crate) fn read_sstatus() -> usize {
    let sstatus: usize;
    // SAFETY: reading a supervisor CSR in S-mode has no side
    // effects.
    unsafe { core::arch::asm!("csrr {}, sstatus", out(reg) sstatus) }
    sstatus
}

/// Clear `sstatus.SIE` (disable supervisor interrupts).
#[cfg(target_arch = "riscv64")]
pub(crate) fn clear_sie() {
    // SAFETY: S-mode may write `sstatus`; callers use this as the
    // interrupt-disable half of the kernel's lock discipline.
    unsafe { core::arch::asm!("csrci sstatus, 2") }
}

/// Set `sstatus.SIE` (enable supervisor interrupts).
#[cfg(target_arch = "riscv64")]
pub(crate) fn set_sie() {
    // SAFETY: S-mode may write `sstatus`; callers enable only
    // after traps, timer, and scheduler are wired, or when
    // restoring a guard's saved state.
    unsafe { core::arch::asm!("csrsi sstatus, 2") }
}

/// Set `sstatus.SUM` so the kernel may dereference validated user
/// buffers.
#[cfg(target_arch = "riscv64")]
pub(crate) fn enable_sum() {
    // SAFETY: S-mode may write `sstatus`; SUM is set once by the
    // userspace loader and carried in user trap frames thereafter.
    unsafe { core::arch::asm!("csrs sstatus, {}", in(reg) 1usize << 18) }
}

/// Wait for an interrupt. On the host twin there is no `wfi`, and
/// the idle paths that call this are never driven there.
pub(crate) fn wait_for_interrupt() {
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: `wfi` in S-mode parks the hart until an enabled
        // interrupt arrives; callers loop, so an early wakeup is
        // harmless.
        unsafe { core::arch::asm!("wfi") }
    }
    #[cfg(not(target_arch = "riscv64"))]
    core::hint::spin_loop();
}

/// Read the `time` CSR.
#[cfg(target_arch = "riscv64")]
pub(crate) fn read_time() -> u64 {
    let t: u64;
    // SAFETY: reading `time` in S-mode has no side effects.
    unsafe { core::arch::asm!("csrr {}, time", out(reg) t) }
    t
}

/// Write `stimecmp`. Only called when the DTB proved Sstc exists;
/// writing it without Sstc would raise illegal instruction.
#[cfg(target_arch = "riscv64")]
pub(crate) fn write_stimecmp(deadline: u64) {
    // SAFETY: the timer code calls this only after DTB detection
    // of the Sstc extension, never as a probe.
    unsafe { core::arch::asm!("csrw stimecmp, {}", in(reg) deadline) }
}

/// Install `stvec` in direct mode.
#[cfg(target_arch = "riscv64")]
pub(crate) fn write_stvec(addr: usize) {
    // SAFETY: `addr` is the binary crate's trap-entry address;
    // this runs once per hart before interrupts are enabled.
    unsafe { core::arch::asm!("csrw stvec, {}", in(reg) addr) }
}

/// Point `sscratch` at a hart's trap frame.
#[cfg(target_arch = "riscv64")]
pub(crate) fn write_sscratch(addr: usize) {
    // SAFETY: `addr` is that hart's static trap frame; this runs
    // once per hart before any trap can occur on it.
    unsafe { core::arch::asm!("csrw sscratch, {}", in(reg) addr) }
}

/// Set bits in `sie` (timer/external interrupt enables).
#[cfg(target_arch = "riscv64")]
pub(crate) fn set_sie_mask(mask: usize) {
    // SAFETY: S-mode may write `sie`; callers set STIE/SEIE only
    // after the trap entry, timer, and PLIC are wired.
    unsafe { core::arch::asm!("csrs sie, {}", in(reg) mask) }
}

/// Read `scause` in the trap handler.
#[cfg(target_arch = "riscv64")]
pub(crate) fn read_scause() -> usize {
    let cause: usize;
    // SAFETY: reading `scause` in S-mode trap context has no side
    // effects.
    unsafe { core::arch::asm!("csrr {}, scause", out(reg) cause) }
    cause
}

/// Read `sscratch`: the current task's trap-frame pointer.
#[cfg(target_arch = "riscv64")]
pub(crate) fn read_sscratch() -> usize {
    let ptr: usize;
    // SAFETY: reading `sscratch` in S-mode has no side effects;
    // the trap entry and switch paths maintain it as the current
    // task's frame pointer.
    unsafe { core::arch::asm!("csrr {}, sscratch", out(reg) ptr) }
    ptr
}

/// Write a raw `satp` value and fence the TLB.
#[cfg(target_arch = "riscv64")]
pub(crate) fn load_satp_value(satp: usize) {
    // SAFETY: callers pass either a root built by the MMU code
    // below (identity-mapped kernel in every root, so execution
    // continues across the write) or a previously read raw value
    // being restored. The fence drops stale translations.
    unsafe {
        core::arch::asm!("csrw satp, {}", in(reg) satp);
        core::arch::asm!("sfence.vma");
    }
}

/// Read the current raw `satp` value.
#[cfg(target_arch = "riscv64")]
pub(crate) fn read_satp() -> usize {
    let satp: usize;
    // SAFETY: reading `satp` in S-mode has no side effects.
    unsafe { core::arch::asm!("csrr {}, satp", out(reg) satp) }
    satp
}

/// Fence the TLB.
#[cfg(target_arch = "riscv64")]
pub(crate) fn flush_tlb() {
    // SAFETY: `sfence.vma` in S-mode only drops cached
    // translations; it cannot fault.
    unsafe { core::arch::asm!("sfence.vma") }
}

// ---------------------------------------------------------------------
// SBI
// ---------------------------------------------------------------------

/// One SBI call through OpenSBI.
#[cfg(target_arch = "riscv64")]
pub(crate) fn sbi_call(
    eid: usize,
    fid: usize,
    arg0: usize,
    arg1: usize,
    arg2: usize,
) -> (isize, usize) {
    let error: isize;
    let value: usize;
    // SAFETY: `ecall` from S-mode enters OpenSBI with the SBI
    // register convention (a7 = extension, a6 = function, a0-a2 =
    // arguments, a3-a5 zero); the firmware returns error/value in
    // a0/a1 and preserves the other registers.
    unsafe {
        core::arch::asm!(
            "ecall",
            inlateout("a0") arg0 => error,
            inlateout("a1") arg1 => value,
            in("a2") arg2,
            in("a3") 0,
            in("a4") 0,
            in("a5") 0,
            in("a6") fid,
            in("a7") eid,
            options(nostack),
        );
    }
    (error, value)
}

// ---------------------------------------------------------------------
// Entry symbols defined by the binary crate's assembly
// ---------------------------------------------------------------------

#[cfg(target_arch = "riscv64")]
unsafe extern "C" {
    // SAFETY: these symbols are defined by the binary crate's
    // entry assembly (`src/riscv_entry.rs`) and resolved at the
    // final link; the kernel only takes their addresses.
    fn riscv_trap_entry();
    fn riscv_user_entry();
    fn _start();
}

/// Address of the trap-entry assembly, for `stvec`.
#[cfg(target_arch = "riscv64")]
pub(crate) fn trap_entry_addr() -> usize {
    riscv_trap_entry as *const () as usize
}

/// Address of the user-entry stub, the first `ret` target of a
/// user task.
#[cfg(target_arch = "riscv64")]
pub(crate) fn user_entry_addr() -> u64 {
    riscv_user_entry as *const () as u64
}

/// Address of `_start`, the HSM start address for secondary harts.
#[cfg(target_arch = "riscv64")]
pub(crate) fn start_addr() -> usize {
    _start as *const () as usize
}

// ---------------------------------------------------------------------
// Trap frames
// ---------------------------------------------------------------------

/// The per-hart trap frames: what `sscratch` points at before any
/// task exists on that hart. One frame per hart; statics in BSS,
/// zero-initialised.
static mut HART_TRAP_FRAMES: [RiscvTrapFrame; MAX_HARTS] = [RiscvTrapFrame::new(); MAX_HARTS];

/// The trap frame pointer for `hart` (clamped to the table).
pub(crate) fn hart_trap_frame(hart: usize) -> *mut RiscvTrapFrame {
    let hart = hart.min(MAX_HARTS - 1);
    // SAFETY: `hart` is clamped into the static table; taking the
    // address does not dereference it. Each hart uses only its
    // own frame.
    unsafe {
        core::ptr::addr_of_mut!(HART_TRAP_FRAMES)
            .cast::<RiscvTrapFrame>()
            .add(hart)
    }
}

/// Borrow the trap frame a trap arrived with.
pub(crate) fn trap_frame_mut<'a>(frame: *mut RiscvTrapFrame) -> &'a mut RiscvTrapFrame {
    // SAFETY: the assembly entry passes the `sscratch` frame it
    // just saved registers into (null is checked by the caller
    // before this), and the handler holds the only borrow.
    unsafe { &mut *frame }
}

/// Pre-fill a virgin frame's `sstatus`.
pub(crate) fn set_trap_frame_sstatus(frame: *mut RiscvTrapFrame, sstatus: usize) {
    // SAFETY: `frame` is a hart's static boot frame or a worker
    // frame inside its leaked task buffer, written during task
    // creation with interrupts off.
    unsafe { (*frame).sstatus = sstatus }
}

/// Record the owning hart in a frame; the trap entry loads `tp`
/// from it on every trap.
pub(crate) fn set_trap_frame_hart_id(frame: *mut RiscvTrapFrame, hart: usize) {
    // SAFETY: as for `set_trap_frame_sstatus`; the hart is clamped
    // to the frame table.
    unsafe { (*frame).hart_id = hart.min(MAX_HARTS - 1) }
}

/// Initialise a worker/user frame inside its task buffer.
pub(crate) fn init_task_trap_frame(
    frame_ptr: usize,
    sstatus: usize,
    hart: usize,
) -> &'static mut RiscvTrapFrame {
    // SAFETY: `frame_ptr` is the bottom of a leaked, zeroed task
    // buffer reserved for exactly one trap frame; the task has
    // not run yet, so this is the only borrow.
    let frame = unsafe { &mut *(frame_ptr as *mut RiscvTrapFrame) };
    frame.sstatus = sstatus;
    frame.hart_id = hart.min(MAX_HARTS - 1);
    frame
}

/// Read a frame's recorded hart id (host tests recover the frame
/// pointer from the task's stack top).
#[cfg(test)]
pub(crate) fn trap_frame_hart_id(frame: *const RiscvTrapFrame) -> usize {
    // SAFETY: the test passes the frame at the bottom of the
    // task's leaked buffer, which is still alive.
    unsafe { (*frame).hart_id }
}

/// The `satp` root recorded in a task context.
#[cfg(target_arch = "riscv64")]
pub(crate) fn context_satp_root(to: *const Context) -> u64 {
    // SAFETY: `to` came from `context_switch_pointers` under the
    // scheduler lock and the task list has not mutated since.
    unsafe { (*to).satp_root }
}

/// Prepare a user task's kernel stack so the first switch `ret`s
/// into the user-entry stub.
///
/// On riscv64 this is the scheduler crate's layout function. The
/// host twin cannot see it (a dependency is never built with
/// `cfg(test)`), so the host version spells out the same layout:
/// 13 slots, `ra` = entry, `s0`..`s11` = 0, top 16-aligned.
pub(crate) fn prepare_user_kernel_stack(
    stack: *mut u8,
    stack_size: usize,
    entry: u64,
) -> Option<u64> {
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: `stack` is the usable stack above the trap frame
        // in a leaked, task-owned buffer that has not run yet.
        unsafe {
            rustos_scheduler::context::prepare_initial_stack_riscv_raw(stack, stack_size, entry)
        }
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        const SLOTS: usize = 13;
        if stack_size < SLOTS * 8 || stack.is_null() {
            return None;
        }
        let top = (stack as usize + stack_size) & !0xF;
        let rsp = top.checked_sub(SLOTS * 8)?;
        if rsp < stack as usize {
            return None;
        }
        let slots = rsp as *mut u64;
        // SAFETY: the bounds checks above prove `[rsp, rsp + 104)`
        // lies inside the caller's stack buffer.
        unsafe {
            slots.add(0).write(entry);
            for i in 1..SLOTS {
                slots.add(i).write(0);
            }
        }
        Some(rsp as u64)
    }
}

// ---------------------------------------------------------------------
// Device tree and heap bounds
// ---------------------------------------------------------------------

/// Read the DTB header's total size (big-endian u32 at offset 4).
#[cfg(target_arch = "riscv64")]
pub(crate) fn dtb_total_size(dtb_ptr: usize) -> usize {
    // SAFETY: `dtb_ptr` is the non-null DTB pointer OpenSBI handed
    // over in `a1`; the header's first 8 bytes are always present.
    let raw = unsafe { core::ptr::read_unaligned((dtb_ptr + 4) as *const u32) };
    u32::from_be(raw) as usize
}

/// Borrow the DTB bytes after the total size was bounds-checked.
#[cfg(target_arch = "riscv64")]
pub(crate) fn dtb_slice(dtb_ptr: usize, total_size: usize) -> &'static [u8] {
    // SAFETY: `total_size` came from the DTB header and was
    // checked against the kernel's maximum before this call; the
    // firmware DTB lives for the boot's lifetime.
    unsafe { core::slice::from_raw_parts(dtb_ptr as *const u8, total_size) }
}

#[cfg(target_arch = "riscv64")]
extern "C" {
    // SAFETY: these are linker-script symbols bounding the heap
    // reservation; only their addresses are taken.
    static __heap_start: u8;
    static __heap_end: u8;
}

/// The heap's address range, from the linker script.
#[cfg(target_arch = "riscv64")]
pub(crate) fn heap_range() -> (usize, usize) {
    // SAFETY: taking the addresses of the linker symbols does not
    // dereference them.
    unsafe {
        (
            &__heap_start as *const u8 as usize,
            &__heap_end as *const u8 as usize,
        )
    }
}

/// Initialise the global allocator over the linker-script heap.
/// Returns the heap size in bytes.
#[cfg(target_arch = "riscv64")]
pub(crate) fn init_heap(allocator: &LockedHeap) -> usize {
    let (start, end) = heap_range();
    let size = end - start;
    // SAFETY: the linker reservation is kernel-owned, identity
    // mapped, and untouched before this runs once at boot, before
    // any allocation.
    unsafe { allocator.lock().init(start as *mut u8, size) }
    size
}

// ---------------------------------------------------------------------
// Sv39 table statics
// ---------------------------------------------------------------------

/// One 4 KiB page table, 4 KiB aligned.
#[cfg(target_arch = "riscv64")]
#[repr(align(4096))]
#[derive(Clone, Copy)]
struct AlignedTable(Sv39Table);

/// The shared kernel root table (level 2).
#[cfg(target_arch = "riscv64")]
static mut ROOT_TABLE: AlignedTable = AlignedTable([0; 512]);
/// The L1 table for VPN[2] = 0 (the low 1 GiB: devices).
#[cfg(target_arch = "riscv64")]
static mut LOW_L1_TABLE: AlignedTable = AlignedTable([0; 512]);
/// The L1 table for VPN[2] = 2 (RAM at `0x80000000`).
#[cfg(target_arch = "riscv64")]
static mut RAM_L1_TABLE: AlignedTable = AlignedTable([0; 512]);

/// Pool of tables for per-task roots and user mappings. Each
/// table is handed out once and never freed.
#[cfg(target_arch = "riscv64")]
const MAP_POOL_LEN: usize = 128;
#[cfg(target_arch = "riscv64")]
static mut MAP_POOL: [AlignedTable; MAP_POOL_LEN] = [AlignedTable([0; 512]); MAP_POOL_LEN];
#[cfg(target_arch = "riscv64")]
static MAP_POOL_NEXT: AtomicUsize = AtomicUsize::new(0);

/// Build the identity map's tables. Returns the root table's
/// physical address (== its address: identity-mapped).
///
/// The RAM megapages overlapping a userspace slot stay invalid so
/// the loader can map 4 KiB user pages there later; `user_ranges`
/// is the layout's slot list.
#[cfg(target_arch = "riscv64")]
pub(crate) fn init_identity_tables(
    ram_len: usize,
    ram_base: usize,
    user_ranges: &[(u64, u64)],
    dev_flags: u64,
    ram_flags: u64,
) -> usize {
    // SAFETY: this runs once at boot with interrupts off, before
    // `satp` is loaded; the three statics are exclusively borrowed
    // here and only read (device L1) or copied (RAM L1) afterwards.
    unsafe {
        let root = &mut *core::ptr::addr_of_mut!(ROOT_TABLE);
        let low = &mut *core::ptr::addr_of_mut!(LOW_L1_TABLE);
        let ram = &mut *core::ptr::addr_of_mut!(RAM_L1_TABLE);
        // Root pointers (V only: R=W=X=0 means "next level").
        root.0[0] = pte_new(low.0.as_ptr() as usize, 0);
        root.0[2] = pte_new(ram.0.as_ptr() as usize, 0);
        // Low 1 GiB: 512 megapages, devices (R/W, no X).
        for (i, slot) in low.0.iter_mut().enumerate() {
            *slot = pte_new(i * 2 * 1024 * 1024, dev_flags);
        }
        // RAM: ram_len rounded up to whole megapages, skipping
        // the userspace slots.
        let pages = ram_len.div_ceil(2 * 1024 * 1024);
        for (i, slot) in ram.0.iter_mut().take(pages).enumerate() {
            let base = ram_base + i * 2 * 1024 * 1024;
            if user_ranges.iter().any(|(start, end)| {
                base < *end as usize && base + 2 * 1024 * 1024 > *start as usize
            }) {
                continue;
            }
            *slot = pte_new(base, ram_flags);
        }
        root.0.as_ptr() as usize
    }
}

/// The shared kernel root table's physical address.
#[cfg(target_arch = "riscv64")]
pub(crate) fn identity_root_pa() -> usize {
    // SAFETY: taking the static's address does not dereference it;
    // the table lives for the kernel's lifetime.
    unsafe { &*core::ptr::addr_of!(ROOT_TABLE) }.0.as_ptr() as usize
}

/// Hand out one zeroed table from the static pool, or `None` when
/// the pool is empty. Tables are never freed or reused.
#[cfg(target_arch = "riscv64")]
pub(crate) fn alloc_map_table() -> Option<*mut Sv39Table> {
    let i = MAP_POOL_NEXT.fetch_add(1, Ordering::SeqCst);
    if i >= MAP_POOL_LEN {
        return None;
    }
    // SAFETY: the atomic counter hands each index out exactly
    // once, and the pool tables are zero-initialised statics.
    let table = unsafe {
        &mut *core::ptr::addr_of_mut!(MAP_POOL)
            .cast::<AlignedTable>()
            .add(i)
    };
    Some(&mut table.0)
}

/// Build one userspace task's root: shared device L1, per-task
/// copy of the RAM L1. Returns the root's physical address, or
/// `None` when the table pool is empty.
#[cfg(target_arch = "riscv64")]
pub(crate) fn create_user_root_tables() -> Option<usize> {
    let root = alloc_map_table()?;
    let ram_l1 = alloc_map_table()?;
    // SAFETY: both tables were just handed out exclusively by the
    // pool; the shared L1 tables are read-only after
    // `init_identity_tables`, which ran before any user load.
    unsafe {
        let low = &*core::ptr::addr_of!(LOW_L1_TABLE);
        let ram = &*core::ptr::addr_of!(RAM_L1_TABLE);
        let root_table = &mut *root;
        let l1_table = &mut *ram_l1;
        l1_table.copy_from_slice(&ram.0);
        root_table[0] = pte_new(low.0.as_ptr() as usize, 0);
        root_table[2] = pte_new(ram_l1 as *const Sv39Table as usize, 0);
    }
    Some(root as *const Sv39Table as usize)
}

// ---------------------------------------------------------------------
// ABI entry symbols
// ---------------------------------------------------------------------

/// Rust trap handler entry, called by `riscv_trap_entry`.
///
/// SAFETY: `no_mangle` is an ABI promise. The symbol name is the
/// one the trap-entry assembly calls, `frame` is that assembly's
/// trap-frame pointer, and no other definition exists.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn riscv_trap_handler(frame: *mut RiscvTrapFrame) {
    crate::arch::riscv64::trap::riscv_trap_handler_impl(frame)
}

/// Boot-hart Rust entry, called by `_start`.
///
/// SAFETY: as for `riscv_trap_handler`; `_start` passes the hart
/// id and DTB pointer in `a0`/`a1`, and this symbol is unique.
#[cfg(target_arch = "riscv64")]
#[unsafe(no_mangle)]
pub(crate) extern "C" fn riscv_kernel_main(hart_id: usize, dtb_ptr: usize) -> ! {
    crate::arch::riscv64::start::riscv_kernel_main_impl(hart_id, dtb_ptr)
}

/// Secondary-hart Rust entry, called by `_start`.
///
/// SAFETY: as for `riscv_kernel_main`; the marker bit has already
/// been cleared from the DTB pointer by `_start`.
#[cfg(target_arch = "riscv64")]
#[unsafe(no_mangle)]
pub(crate) extern "C" fn riscv_secondary_main(hart_id: usize, dtb_ptr: usize) -> ! {
    crate::arch::riscv64::smp::riscv_secondary_main_impl(hart_id, dtb_ptr)
}
