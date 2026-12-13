//! Paging and heap setup.
//!
//! * [`init`] — build an `OffsetPageTable` from the bootloader's
//!   physical-memory mapping, so the kernel can translate virtual
//!   addresses and map new pages.
//! * [`BootInfoFrameAllocator`] — hands out 4 KiB physical frames from
//!   the `Usable` regions of the bootloader memory map, and nothing else.
//! * [`init_heap`] — map 2 MiB for the kernel heap at a fixed virtual
//!   address and initialise the global [`ALLOCATOR`].
//!
//! The heap is what makes `Box`, `Vec`, and `Rc` available in the kernel
//! (`alloc` crate). The raw page-table and frame operations live in
//! the audited layer; this module owns the heap layout and policy.

use bootloader_api::info::MemoryRegion;
use bootloader_api::BootInfo;
use linked_list_allocator::LockedHeap;
use x86_64::structures::paging::mapper::MapToError;
use x86_64::structures::paging::{
    FrameAllocator, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

/// The boot frame allocator (audited layer: its `FrameAllocator`
/// implementation is the raw part).
pub use crate::audited::x86_64::BootInfoFrameAllocator;

/// Global heap allocator. Empty until [`init_heap`] runs.
///
/// Only registered as *the* global allocator on the kernel target.
/// Under `#[cfg(test)]` the test harness needs the normal std allocator
/// to run at all, so the attribute is gated off there — and the heap
/// test below exercises a local `Heap` instead of this static.
#[cfg_attr(not(test), global_allocator)]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// Virtual address of the start of the kernel heap.
///
/// Deliberately distinctive (`0x4444…`): heap addresses are
/// instantly recognizable in boot logs. The worker task's stack
/// prints as `0x4444444402c0-0x4444444442c0`, which looks like a
/// fill/uninitialized value but is a real heap address (heap start
/// + 0x2c0 — the first allocations of the boot land just past the
///   base). Do not "fix" the address: it is the heap base, not
///   uninitialized memory.
pub const HEAP_START: usize = 0x_4444_4444_0000;
/// Size of the kernel heap, in bytes (16 MiB).
///
/// 100 KiB until Batch 14: the ramdisk copy alone is 1 MiB (see
/// `crate::fs::install_ramdisk`), so the heap grew to 2 MiB — the
/// image plus ~1 MiB of headroom for the scheduler's task stacks
/// and the TTY shadow buffer. Batch 15: the whole 8 MiB disk
/// partition is cached in heap too (see `crate::fs::DiskFs`), so
/// the heap grew to 16 MiB — ramdisk 1 MiB + disk 8 MiB + ~7 MiB
/// of headroom. Mapped up front by [`init_heap`] (4096 frames
/// from the usable regions). The disk cache is the whole
/// partition, not a block cache — a real cache is a later batch.
pub const HEAP_SIZE: usize = 16 * 1024 * 1024;

/// Create an `OffsetPageTable` for the kernel's own page tables.
///
/// `physical_memory_offset` must be the offset the bootloader
/// mapped all of physical memory at (requested in the kernel's
/// `BootloaderConfig`); the only caller passes the value from
/// `BootInfo` at boot.
pub fn init(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    crate::audited::x86_64::init_offset_page_table(physical_memory_offset)
}

/// Map the heap pages and initialise the global allocator.
///
/// # Errors
///
/// Returns the mapping error if any heap page cannot be mapped (e.g.
/// the frame allocator ran out of usable frames).
pub fn init_heap(
    mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapToError<Size4KiB>> {
    let page_range = {
        let heap_start = VirtAddr::new(HEAP_START as u64);
        let heap_end = heap_start + HEAP_SIZE as u64;
        let heap_start_page = Page::containing_address(heap_start);
        let heap_end_page = Page::containing_address(heap_end - 1u64);
        Page::range_inclusive(heap_start_page, heap_end_page)
    };

    for page in page_range {
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapToError::FrameAllocationFailed)?;
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        crate::audited::x86_64::map_page(mapper, page, frame, flags, frame_allocator)?.flush();
    }

    crate::audited::x86_64::init_locked_heap(&ALLOCATOR, HEAP_START, HEAP_SIZE);
    Ok(())
}

/// Map one 4 KiB MMIO page identity-mapped (virtual address ==
/// physical address) with PRESENT | WRITABLE | NO_CACHE, so the kernel
/// can touch a device's registers (e.g. the LAPIC at `0xFEE00000` and
/// the IOAPIC at `0xFEC00000`). The frame is the device's own address,
/// not one from the allocator — the allocator is only used for the
/// intermediate page-table frames `map_to` may need.
///
/// `phys_addr` must really be a device register page (mapping RAM
/// as uncacheable MMIO, or mapping the wrong device, corrupts the
/// machine's view of memory); callers pass known device bases.
pub fn map_mmio_page(
    mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    phys_addr: u64,
) -> Result<(), MapToError<Size4KiB>> {
    let page = Page::containing_address(VirtAddr::new(phys_addr));
    let frame = PhysFrame::containing_address(PhysAddr::new(phys_addr));
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_CACHE;
    crate::audited::x86_64::map_page(mapper, page, frame, flags, frame_allocator)?.flush();
    Ok(())
}

/// Re-exported so `main.rs` can name the type without reaching into
/// `bootloader_api` itself.
pub type KernelBootInfo = BootInfo;
/// Re-exported memory-region type, for documentation and tests.
pub type KernelMemoryRegion = MemoryRegion;

#[cfg(test)]
mod tests {
    use core::alloc::Layout;
    use linked_list_allocator::Heap;

    #[test]
    fn heap_alloc_works_after_init() {
        // A scratch heap on the test stack: the same linked-list heap
        // the kernel uses, just pointed at test memory instead of
        // mapped pages — and a *local* Heap, not the global allocator,
        // because the test harness itself needs the std allocator.
        let mut heap = Heap::empty();
        crate::audited::x86_64::init_test_heap(&mut heap);
        assert!(heap.free() > 0);

        let layout = Layout::from_size_align(8, 8).unwrap();
        let ptr = heap.allocate_first_fit(layout).unwrap();
        assert_eq!(crate::audited::x86_64::test_heap_write_read(ptr), 0xab);
        assert!(heap.used() >= 8);

        crate::audited::x86_64::test_heap_deallocate(&mut heap, ptr, layout);
        // Freed memory is reusable: allocate again and get a block back.
        // (`allocate_first_fit` returns `Result`, so unwrapping already
        // proves the pointer is non-null.)
        let again = heap.allocate_first_fit(layout).unwrap();
        crate::audited::x86_64::test_heap_deallocate(&mut heap, again, layout);
    }
}
