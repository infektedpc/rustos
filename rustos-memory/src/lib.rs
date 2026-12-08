//! rustos-memory — no_std memory management for a Rust OS.
//!
//! * `addr` — PhysAddr / VirtAddr types and page constants.
//! * `frame` — bitmap physical frame allocator over a memory map.
//! * `paging` — 4-level x86_64 page-table walk / map / translate.
//! * `sv39` — 3-level RISC-V Sv39 page-table walk / map / translate
//!   (Phase 2 of the RISC-V port).
//! * `heap` — bump allocator and linked-list allocator (hand-rolled).
//!
//! The crate is `#![no_std]` outside tests so it can link into a kernel.
//! Tests run on the host with std.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod addr;
pub mod frame;
pub mod heap;
pub mod paging;
pub mod sv39;

pub use addr::{PhysAddr, VirtAddr, PAGE_SIZE, PAGE_MASK, PAGE_SHIFT};
pub use frame::{BitmapFrameAllocator, FrameError, MemoryRegion};
pub use heap::{AllocError, BumpAllocator, LinkedListAllocator};
pub use paging::{Mapper, PageTable, PageTableEntry};
pub use sv39::{
    is_canonical, pte_is_leaf, pte_is_valid, pte_new, pte_pa, vpn, Sv39MapError, Sv39Mapper,
    Sv39Table, SV39_ENTRY_COUNT, SV39_PTE_A, SV39_PTE_D, SV39_PTE_G, SV39_PTE_PPN_MASK,
    SV39_PTE_R, SV39_PTE_U, SV39_PTE_V, SV39_PTE_W, SV39_PTE_X,
};

/// Align `value` up to `align` (align must be a power of two).
pub const fn align_up(value: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (value + align - 1) & !(align - 1)
}

/// Align `value` down to `align` (align must be a power of two).
pub const fn align_down(value: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    value & !(align - 1)
}
