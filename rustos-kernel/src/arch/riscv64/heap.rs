//! The riscv64 kernel heap (Phase 2 of the RISC-V port): the one
//! global allocator.
//!
//! The heap is a 1 MiB reservation after the kernel stack in the
//! linker script (`__heap_start`..`__heap_end`) — kernel-owned
//! memory, identity-mapped by the Sv39 identity map. Exactly one
//! `#[global_allocator]` per binary (the same rule as x86, and as
//! the userspace programs): the `linked_list_allocator::LockedHeap`
//! here. The scheduler's task stacks come from this heap
//! (`Box::leak`ed, never freed — no reaper yet, like the x86 worker
//! stack).

use linked_list_allocator::LockedHeap;

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// The heap's address range, from the linker script.
pub fn heap_range() -> (usize, usize) {
    crate::audited::riscv64::heap_range()
}

/// Initialise the global allocator over the linker-script heap.
/// Returns the heap size in bytes. Must run before any allocation
/// (the scheduler's task list, the task stacks) — and after the DTB
/// parse (the DTB lives at the top of RAM, far above the heap, but
/// the parse must complete before any heap use anyway).
pub fn init_heap() -> usize {
    crate::audited::riscv64::init_heap(&ALLOCATOR)
}
