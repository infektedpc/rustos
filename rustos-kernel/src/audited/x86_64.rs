//! Audited x86_64 operations: page-table mutation, the boot frame
//! allocator, GDT/TSS/IDT installation, syscall entry stubs and
//! MSRs, APIC/serial/VGA device construction, AHCI DMA frames, and
//! the `int 0x80` invocation.
//!
//! The two entry stubs' assembly lives here verbatim; only the
//! file it sits in changed. Their symbols, register contracts, and
//! comments are unchanged.

use core::cell::UnsafeCell;

use bootloader_api::info::MemoryRegionKind;
#[cfg(test)]
use bootloader_api::info::{FrameBuffer, FrameBufferInfo};
use linked_list_allocator::LockedHeap;
use rustos_interrupts::apic::VolatileRegWindow;
use rustos_storage::ahci_disk::AhciDma;
use uart_16550::SerialPort;
use x86_64::structures::gdt::SegmentSelector;
use x86_64::structures::idt::InterruptDescriptorTable;
use x86_64::structures::paging::mapper::{FlagUpdateError, MapToError, MapperFlush};
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::{PhysAddr, PrivilegeLevel, VirtAddr};

use crate::arch::x86_64::gdt::DOUBLE_FAULT_IST_INDEX;
use crate::arch::x86_64::interrupts;
use crate::arch::x86_64::vga::{Buffer, ScreenChar};
use crate::syscall::SYSCALL_VECTOR;

// ---------------------------------------------------------------------
// Paging and heap
// ---------------------------------------------------------------------

/// Build the offset page table over the bootloader's active
/// level-4 table.
pub(crate) fn init_offset_page_table(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    use x86_64::registers::control::Cr3;

    let (level_4_table_frame, _) = Cr3::read();
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut x86_64::structures::paging::PageTable = virt.as_mut_ptr();
    // SAFETY: `physical_memory_offset` is the bootloader's
    // physical-memory mapping requested in `BOOTLOADER_CONFIG`,
    // and CR3 still holds the bootloader's level-4 table; this
    // runs once at boot and the mapper is the only borrow.
    let level_4_table = unsafe { &mut *page_table_ptr };
    // SAFETY: the level-4 table and offset are the bootloader's
    // own mapping, as above.
    unsafe { OffsetPageTable::new(level_4_table, physical_memory_offset) }
}

/// Map one page and flush the TLB entry.
pub(crate) fn map_page(
    mapper: &mut OffsetPageTable,
    page: Page<Size4KiB>,
    frame: PhysFrame,
    flags: PageTableFlags,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<MapperFlush<Size4KiB>, MapToError<Size4KiB>> {
    // SAFETY: callers map either fresh heap/user pages onto frames
    // from the boot allocator, or a device page identity-mapped as
    // MMIO; no live reference aliases the page being mapped.
    unsafe { mapper.map_to(page, frame, flags, frame_allocator) }
}

/// Update one mapped page's flags and flush the TLB entry.
pub(crate) fn update_page_flags(
    mapper: &mut OffsetPageTable,
    page: Page<Size4KiB>,
    flags: PageTableFlags,
) -> Result<MapperFlush<Size4KiB>, FlagUpdateError> {
    // SAFETY: the page is one the userspace loader mapped for this
    // task; tightening its flags to the segment permissions is
    // the loader's protect phase, before the task runs.
    unsafe { mapper.update_flags(page, flags) }
}

/// Initialise a locked heap over a mapped region.
pub(crate) fn init_locked_heap(allocator: &LockedHeap, start: usize, size: usize) {
    // SAFETY: the caller mapped `[start, start + size)` writable
    // for the heap and this runs once, before any allocation.
    unsafe { allocator.lock().init(start as *mut u8, size) }
}

/// A frame allocator backed by the bootloader's memory map.
///
/// Yields each 4 KiB frame of every `Usable` region exactly once,
/// in address order. Frames belonging to the bootloader, the
/// kernel image, or unknown firmware regions are never handed out.
pub struct BootInfoFrameAllocator {
    memory_regions: &'static bootloader_api::info::MemoryRegions,
    next: usize,
}

impl BootInfoFrameAllocator {
    /// Build the allocator over the bootloader's memory regions.
    /// The only caller passes `BootInfo::memory_regions` for this
    /// boot; a stale or fabricated map could hand out frames that
    /// are in use, so this must never be called with anything else.
    pub fn init(memory_regions: &'static bootloader_api::info::MemoryRegions) -> Self {
        BootInfoFrameAllocator {
            memory_regions,
            next: 0,
        }
    }

    /// Iterator over all usable 4 KiB frames, in address order.
    fn usable_frames(&self) -> impl Iterator<Item = PhysFrame> {
        // The bootloader's memory map: only `Usable` regions are ours.
        let regions = self.memory_regions.iter();
        let usable_regions = regions.filter(|r| r.kind == MemoryRegionKind::Usable);
        // Each region yields its 4 KiB frames, low address first.
        let addr_ranges = usable_regions.map(|r| (r.start..r.end).step_by(4096));
        let frame_starts = addr_ranges.flatten();
        frame_starts.map(|addr| PhysFrame::containing_address(PhysAddr::new(addr)))
    }
}

// SAFETY: `init` is only called with this boot's bootloader memory
// map, `usable_frames` yields each usable frame exactly once, and
// `next` only moves forward, so no frame is ever handed out twice
// or while in use.
unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        let frame = self.usable_frames().nth(self.next);
        self.next += 1;
        frame
    }
}

// ---------------------------------------------------------------------
// GDT / TSS / IDT
// ---------------------------------------------------------------------

/// Top of the dedicated double-fault stack.
pub(crate) fn double_fault_stack_top<const N: usize>() -> VirtAddr {
    // A function-local static: lives for the whole run, touched
    // only here, once, at first use.
    static mut STACK: [u8; 4096 * 5] = [0; 4096 * 5];
    debug_assert_eq!(N, 4096 * 5);
    let stack_start = VirtAddr::from_ptr(&raw const STACK);
    stack_start + N as u64
}

/// Set `TSS.rsp[0]`, the stack the CPU switches to on a privilege
/// change.
pub(crate) fn write_tss_rsp0(tss: &TaskStateSegment, top: VirtAddr) {
    let tss = &raw const *tss as *mut TaskStateSegment;
    // SAFETY: the TSS is a lazy static at a fixed address for the
    // whole run, this is single-CPU, and every caller runs with
    // interrupts disabled, so no interrupt can read the TSS
    // concurrently with the write.
    unsafe { (*tss).privilege_stack_table[0] = top }
}

/// Load the segment registers and TSS after `GDT.load()`.
pub(crate) fn load_segment_registers(
    code: SegmentSelector,
    data: SegmentSelector,
    tss: SegmentSelector,
) {
    use x86_64::instructions::segmentation::{Segment, CS, DS, ES, SS};
    use x86_64::instructions::tables::load_tss;

    // SAFETY: the selectors come from the GDT that was just
    // loaded: kernel code, kernel data, and the TSS descriptor.
    // This runs once, early, before interrupts are enabled.
    unsafe {
        CS::set_reg(code);
        SS::set_reg(data);
        DS::set_reg(data);
        ES::set_reg(data);
        load_tss(tss);
    }
}

/// Build the IDT with an explicit code selector on every entry.
///
/// The x86_64 crate's `set_handler_fn` fills each gate's code
/// selector from the live `CS` register at build time; the
/// explicit selector removes that variable from the table.
pub(crate) fn build_idt(cs: SegmentSelector) -> InterruptDescriptorTable {
    let mut idt = InterruptDescriptorTable::new();
    // SAFETY: every handler is a kernel `extern "x86-interrupt"`
    // function with the signature its gate expects, `cs` is the
    // loaded GDT's kernel code selector, the double-fault gate
    // uses the IST stack the TSS provides, and the syscall gate
    // points at the audited entry stub below at DPL 3.
    unsafe {
        idt.divide_error
            .set_handler_fn(interrupts::divide_error_handler)
            .set_code_selector(cs);
        idt.debug
            .set_handler_fn(interrupts::debug_handler)
            .set_code_selector(cs);
        idt.non_maskable_interrupt
            .set_handler_fn(interrupts::nmi_handler)
            .set_code_selector(cs);
        idt.breakpoint
            .set_handler_fn(interrupts::breakpoint_handler)
            .set_code_selector(cs);
        idt.overflow
            .set_handler_fn(interrupts::overflow_handler)
            .set_code_selector(cs);
        idt.bound_range_exceeded
            .set_handler_fn(interrupts::bound_range_handler)
            .set_code_selector(cs);
        idt.invalid_opcode
            .set_handler_fn(interrupts::invalid_opcode_handler)
            .set_code_selector(cs);
        idt.device_not_available
            .set_handler_fn(interrupts::device_not_available_handler)
            .set_code_selector(cs);
        idt.double_fault
            .set_handler_fn(interrupts::double_fault_handler)
            .set_code_selector(cs)
            .set_stack_index(DOUBLE_FAULT_IST_INDEX);
        idt.invalid_tss
            .set_handler_fn(interrupts::invalid_tss_handler)
            .set_code_selector(cs);
        idt.segment_not_present
            .set_handler_fn(interrupts::segment_not_present_handler)
            .set_code_selector(cs);
        idt.stack_segment_fault
            .set_handler_fn(interrupts::stack_segment_fault_handler)
            .set_code_selector(cs);
        idt.general_protection_fault
            .set_handler_fn(interrupts::general_protection_fault_handler)
            .set_code_selector(cs);
        idt.page_fault
            .set_handler_fn(interrupts::page_fault_handler)
            .set_code_selector(cs);
        idt.x87_floating_point
            .set_handler_fn(interrupts::x87_floating_point_handler)
            .set_code_selector(cs);
        idt.alignment_check
            .set_handler_fn(interrupts::alignment_check_handler)
            .set_code_selector(cs);
        idt.machine_check
            .set_handler_fn(interrupts::machine_check_handler)
            .set_code_selector(cs);
        idt.simd_floating_point
            .set_handler_fn(interrupts::simd_floating_point_handler)
            .set_code_selector(cs);
        idt.virtualization
            .set_handler_fn(interrupts::virtualization_handler)
            .set_code_selector(cs);
        idt.cp_protection_exception
            .set_handler_fn(interrupts::cp_protection_handler)
            .set_code_selector(cs);
        idt.hv_injection_exception
            .set_handler_fn(interrupts::hv_injection_handler)
            .set_code_selector(cs);
        idt.vmm_communication_exception
            .set_handler_fn(interrupts::vmm_communication_handler)
            .set_code_selector(cs);
        idt.security_exception
            .set_handler_fn(interrupts::security_exception_handler)
            .set_code_selector(cs);
        idt[rustos_interrupts::idt::TIMER_VECTOR]
            .set_handler_fn(interrupts::timer_interrupt_handler)
            .set_code_selector(cs);
        idt[rustos_interrupts::idt::KEYBOARD_VECTOR]
            .set_handler_fn(interrupts::keyboard_interrupt_handler)
            .set_code_selector(cs);
        // Syscall gate (vector 0x80): an INTERRUPT gate, not a trap
        // gate (see crate::syscall for why — the yield path locks
        // the same SCHEDULER mutex the timer IRQ takes), DPL 3 so
        // userspace can invoke it. The handler is the assembly stub
        // below, not a Rust x86-interrupt function: the stub needs
        // the trap's general-purpose registers, which the
        // InterruptStackFrame does not carry.
        idt[SYSCALL_VECTOR]
            .set_handler_addr(syscall_entry_addr())
            .set_code_selector(cs)
            .set_privilege_level(PrivilegeLevel::Ring3);
    }
    idt
}

// ---------------------------------------------------------------------
// Devices: APIC window, serial port, VGA buffer, AHCI DMA
// ---------------------------------------------------------------------

/// Register window over a mapped APIC MMIO page.
pub(crate) fn apic_reg_window(base: usize) -> VolatileRegWindow {
    // SAFETY: the caller mapped the LAPIC/IOAPIC page identity as
    // MMIO immediately before constructing the window.
    unsafe { VolatileRegWindow::new(base) }
}

/// The COM1 serial port.
pub(crate) fn com1_serial_port(port: u16) -> SerialPort {
    // SAFETY: `port` is the conventional COM1 base (0x3F8), owned
    // exclusively by the kernel's global serial static.
    unsafe { SerialPort::new(port) }
}

/// The VGA text buffer at its conventional address. Only reached
/// through the writer after `vga::init` mapped it.
pub(crate) fn vga_text_buffer(addr: u64) -> &'static mut Buffer {
    // SAFETY: `addr` is 0xb8000, the conventional VGA text buffer;
    // the global writer is only used after init mapped it, and the
    // writer mutex serialises access.
    unsafe { &mut *(addr as *mut Buffer) }
}

/// Volatile-read one VGA cell.
pub(crate) fn vga_read_cell(buffer: &Buffer, row: usize, col: usize) -> ScreenChar {
    // SAFETY: the cell is inside the writer's buffer (real VGA
    // memory or a test fake); volatile so the read reaches the
    // device.
    unsafe { core::ptr::read_volatile(&buffer[row][col]) }
}

/// Volatile-write one VGA cell.
pub(crate) fn vga_write_cell(buffer: &mut Buffer, row: usize, col: usize, character: ScreenChar) {
    // SAFETY: as for `vga_read_cell`; volatile so the write
    // reaches the device and is never elided.
    unsafe { core::ptr::write_volatile(&mut buffer[row][col], character) }
}

/// One 4 KiB DMA frame, held for the disk's lifetime.
struct DmaFrame {
    /// Virtual address (through the physical-memory offset).
    virt: *mut u8,
    /// Physical address (what the HBA is programmed with).
    phys: u64,
}

/// The AHCI DMA buffers: four frames from the boot frame
/// allocator, held for the disk's lifetime — the HBA keeps their
/// physical addresses in its port registers.
pub(crate) struct KernelDma {
    cmd_list: DmaFrame,
    fis: DmaFrame,
    cmd_table: DmaFrame,
    data: DmaFrame,
}

impl KernelDma {
    /// Allocate the four frames. `phys_mem_offset` is the
    /// bootloader's physical-memory offset: the frames are already
    /// mapped at `phys + offset`. `None` when out of frames.
    pub(crate) fn new(
        frame_allocator: &mut impl FrameAllocator<Size4KiB>,
        phys_mem_offset: u64,
    ) -> Option<Self> {
        // A closure cannot take `impl Trait` parameters, so the
        // frame taker is a `dyn` closure over the allocator.
        let alloc = |fa: &mut dyn FrameAllocator<Size4KiB>| -> Option<DmaFrame> {
            let frame: PhysFrame = fa.allocate_frame()?;
            let phys = frame.start_address().as_u64();
            Some(DmaFrame {
                virt: (phys_mem_offset + phys) as *mut u8,
                phys,
            })
        };
        Some(Self {
            cmd_list: alloc(frame_allocator)?,
            fis: alloc(frame_allocator)?,
            cmd_table: alloc(frame_allocator)?,
            data: alloc(frame_allocator)?,
        })
    }

    /// The frame's bytes as a mutable slice. The HBA reads/writes
    /// it too, but only while a command runs, and the driver never
    /// holds a slice across a command.
    fn slice(frame: &mut DmaFrame) -> &mut [u8] {
        // SAFETY: the frame is owned by this struct and mapped
        // writable through the physical-memory offset; the slice
        // borrows it only for the caller's immediate use.
        unsafe { core::slice::from_raw_parts_mut(frame.virt, 4096) }
    }
}

impl AhciDma for KernelDma {
    fn command_list(&mut self) -> (&mut [u8], u64) {
        let phys = self.cmd_list.phys;
        (Self::slice(&mut self.cmd_list), phys)
    }

    fn fis(&mut self) -> (&mut [u8], u64) {
        let phys = self.fis.phys;
        (Self::slice(&mut self.fis), phys)
    }

    fn command_table(&mut self) -> (&mut [u8], u64) {
        let phys = self.cmd_table.phys;
        (Self::slice(&mut self.cmd_table), phys)
    }

    fn data_buffer(&mut self) -> (&mut [u8], u64) {
        let phys = self.data.phys;
        (Self::slice(&mut self.data), phys)
    }
}

// SAFETY: the frames are owned by this struct, mapped once at
// mount, and only touched through the driver behind the DISK_FS
// mutex on one CPU. The pointers never escape it.
unsafe impl Send for KernelDma {}

/// A bootloader framebuffer over a test buffer.
#[cfg(test)]
pub(crate) fn bootloader_framebuffer(addr: u64, info: FrameBufferInfo) -> FrameBuffer {
    // SAFETY: the test buffer outlives the framebuffer (leaked
    // where the global terminal keeps it), and `info` describes
    // exactly that buffer.
    unsafe { FrameBuffer::new(addr, info) }
}

// ---------------------------------------------------------------------
// Fast syscall entry state and MSRs
// ---------------------------------------------------------------------

/// The per-CPU `syscall`-entry state, reached through GS after
/// `swapgs`. Single CPU, so one static is the whole table.
///
/// `#[repr(C)]` pins the layout the assembly stub relies on:
/// `kernel_stack_top` at offset 0, `user_rsp` (scratch) at
/// offset 8. The fields are [`UnsafeCell`]s so the static stays in
/// writable memory for the stub's raw stores.
#[repr(C)]
pub struct SyscallGs {
    /// Top of the running task's kernel stack.
    pub kernel_stack_top: UnsafeCell<u64>,
    /// Scratch: the user `rsp`, saved by the stub on entry.
    pub user_rsp: UnsafeCell<u64>,
}

// SAFETY: single CPU; the fields are written only with interrupts
// off (the task switch, and the stub itself), and read only from
// the stub (after `swapgs`, interrupts off) or the same
// interrupt-off paths. No two contexts can touch them at once.
unsafe impl Sync for SyscallGs {}

impl SyscallGs {
    pub(crate) const fn new() -> Self {
        Self {
            kernel_stack_top: UnsafeCell::new(0),
            user_rsp: UnsafeCell::new(0),
        }
    }
}

/// Set the kernel stack the `syscall` stub switches to.
pub(crate) fn set_syscall_gs_kernel_stack_top(gs: &SyscallGs, top: VirtAddr) {
    // SAFETY: the struct lives at a fixed address for the whole
    // run, this is single-CPU, and callers run with interrupts
    // off, so the stub cannot interleave with this write.
    unsafe { *gs.kernel_stack_top.get() = top.as_u64() }
}

/// The stub's current kernel stack top.
pub(crate) fn syscall_gs_kernel_stack_top(gs: &SyscallGs) -> VirtAddr {
    // SAFETY: as for the setter; the read happens on the same
    // interrupt-off paths or in tests.
    VirtAddr::new(unsafe { *gs.kernel_stack_top.get() })
}

/// Enable `EFER.SCE` (the `syscall`/`sysret` instructions).
#[cfg(not(test))]
pub(crate) fn enable_efer_sce() {
    use x86_64::registers::model_specific::{Efer, EferFlags};

    // SAFETY: ring 0 only, called once at boot after the GDT is
    // loaded; `update` preserves the other EFER bits.
    unsafe {
        Efer::update(|flags| {
            flags.insert(EferFlags::SYSTEM_CALL_EXTENSIONS);
        });
    }
}

/// Read back the raw STAR MSR.
#[cfg(not(test))]
pub(crate) fn read_star_raw() -> u64 {
    use x86_64::registers::model_specific::Star;

    // SAFETY: ring 0 only; reading STAR has no side effects.
    unsafe { Star::MSR.read() }
}

/// Read back the raw SFMASK MSR.
#[cfg(not(test))]
pub(crate) fn read_sfmask_raw() -> u64 {
    use x86_64::registers::model_specific::SFMask;

    // SAFETY: ring 0 only; reading SFMASK has no side effects.
    unsafe { SFMask::MSR.read() }
}

/// Read one byte of an entry stub's assembled code (tests pin the
/// stub encodings by scanning its bytes).
#[cfg(test)]
pub(crate) fn stub_code_byte(addr: *const u8, offset: usize) -> u8 {
    // SAFETY: the stub is assembled into the test binary and the
    // tests scan at most 128 bytes from its entry, stopping at the
    // first padding byte.
    unsafe { *addr.add(offset) }
}

/// Read an unaligned i32 from an entry stub's code (a `call`
/// rel32 displacement).
#[cfg(test)]
pub(crate) fn stub_code_i32(addr: *const u8, offset: usize) -> i32 {
    // SAFETY: as for `stub_code_byte`; the displacement lies
    // inside the stub's assembled bytes.
    unsafe { core::ptr::read_unaligned(addr.add(offset) as *const i32) }
}

// ---------------------------------------------------------------------
// Heap test helpers
// ---------------------------------------------------------------------

/// Initialise a local test heap over its static buffer.
#[cfg(test)]
pub(crate) fn init_test_heap(heap: &mut linked_list_allocator::Heap) {
    static mut HEAP_BUF: [u8; 4096] = [0; 4096];
    let heap_ptr = &raw mut HEAP_BUF as *mut u8;
    // SAFETY: the static buffer is exclusively the test heap's,
    // and the test runs once over it.
    unsafe { heap.init(heap_ptr, 4096) }
}

/// Write and read back a byte through a heap allocation pointer.
#[cfg(test)]
pub(crate) fn test_heap_write_read(ptr: core::ptr::NonNull<u8>) -> u8 {
    // SAFETY: `ptr` is a live 8-byte allocation from the test
    // heap, owned by the test.
    unsafe {
        ptr.as_ptr().write_bytes(0xab, 8);
        *ptr.as_ptr()
    }
}

/// Return a test heap allocation.
#[cfg(test)]
pub(crate) fn test_heap_deallocate(
    heap: &mut linked_list_allocator::Heap,
    ptr: core::ptr::NonNull<u8>,
    layout: core::alloc::Layout,
) {
    // SAFETY: `ptr`/`layout` are the live allocation the test heap
    // handed out, freed exactly once.
    unsafe { heap.deallocate(ptr, layout) }
}

// ---------------------------------------------------------------------
// Syscall invocation
// ---------------------------------------------------------------------

/// Issue a real `int 0x80` syscall from kernel code. Only compiled
/// into the kernel binary, never host tests.
#[cfg(not(test))]
pub(crate) fn invoke_int80(number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    // SAFETY: the IDT's vector-0x80 gate is installed before this
    // runs, with the libc register convention the stub expects.
    unsafe {
        core::arch::asm!(
            "int 0x80",
            inlateout("rax") number as i64 => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            options(nostack, preserves_flags),
        );
    }
    ret
}

// ---------------------------------------------------------------------
// Entry stubs (assembly moved verbatim from syscall.rs /
// fast_syscall.rs; symbols and register contracts unchanged)
// ---------------------------------------------------------------------
// The vector-0x80 entry stub: save every general-purpose register,
// call `rustos_syscall_entry` with the trap's arguments, put the
// return value in the saved `rax` slot, restore the registers, `iretq`.
//
// Saved-register offsets from `rbp` (which points at the saved
// `r15` after the pushes): r15 0, r14 8, r13 16, r12 24, r11 32,
// r10 40, r9 48, r8 56, rbp 64, rbx 72, rdi 80, rsi 88, rdx 96,
// rcx 104, rax 112.
//
// The stack is forced 16-byte aligned before the `call` (`and rsp,
// -16`): the stub cannot know the caller's alignment, and the Rust
// dispatcher may use SSE. The saved registers sit above `rbp` and
// are untouched by the alignment or the call's return address.
#[cfg(target_arch = "x86_64")]
// SAFETY: the stub below is the audited entry assembly; its
// register/stack contract is documented in the comment above it
// and pinned by the fast-syscall stub tests.
core::arch::global_asm!(
    ".text",
    ".globl syscall_entry",
    "syscall_entry:",
    "push rax",
    "push rcx",
    "push rdx",
    "push rsi",
    "push rdi",
    "push rbx",
    "push rbp",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov rbp, rsp",
    // Syscall args, per the libc convention (rax = number, rdi = a0,
    // rsi = a1, rdx = a2), into C ABI order for the Rust dispatcher
    // (rdi = number, rsi = a0, rdx = a1, rcx = a2).
    "mov rdi, [rbp + 112]",
    "mov rsi, [rbp + 80]",
    "mov rdx, [rbp + 88]",
    "mov rcx, [rbp + 96]",
    "and rsp, -16",
    "call rustos_syscall_entry",
    // Return value back into the saved rax slot.
    "mov [rbp + 112], rax",
    "mov rsp, rbp",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop r11",
    "pop r10",
    "pop r9",
    "pop r8",
    "pop rbp",
    "pop rbx",
    "pop rdi",
    "pop rsi",
    "pop rdx",
    "pop rcx",
    "pop rax",
    "iretq",
);

#[cfg(target_arch = "x86_64")]
extern "C" {
    fn syscall_entry();
}

/// Address of the vector-0x80 assembly stub, for the IDT gate.
#[cfg(target_arch = "x86_64")]
pub(crate) fn syscall_entry_addr() -> VirtAddr {
    VirtAddr::new(syscall_entry as *const () as u64)
}
// The `syscall`-instruction entry stub: `swapgs` onto the per-CPU
// struct, switch to the running task's kernel stack, save the
// registers the dispatcher may clobber and the user expects back,
// swap GS BACK to the user base, call
// `rustos_syscall_entry_fast` with the trap's arguments, restore,
// `sysret` back to ring 3.
//
// The swap back before the call is load-bearing, not tidy-up (see
// the module docs): the dispatcher can switch tasks (`yield`,
// `msg_recv` blocking) or abandon the stub entirely (`exit` via
// `enter`), and a task switched away or exited mid-syscall must
// leave the user GS state (GS base 0, `KernelGsBase` the struct)
// behind. Through Batch 12 the stub held the kernel GS base
// across the call and only swapped back before `sysret` — so a
// task suspended in `yield` left (GS base = struct,
// `KernelGsBase` = 0) behind, the next task's entry `swapgs`
// inverted the pair, and its first GS-relative store faulted at
// address 0x8. That is the 2026-11-30 second Batch 12 boot fault.
// The epilogue needs no GS access at all (plain pops and a plain
// `mov rsp, [rsp]`), so no swap back is needed after the call:
// on return GS is already the user base (0) and `KernelGsBase`
// already the struct, and `sysretq` returns to ring 3 in that
// state — including on the exit path, which never returns here.
//
// Saved-register offsets from `rbp` (which points at the saved
// `r11` after the pushes): r11 0, rcx 8, r10 16, r9 24, r8 32,
// rdx 40, rsi 48, rdi 56, user_rsp 64.
//
// The stub runs with interrupts off (`SFMASK` masks IF on entry),
// so no IRQ can land between the `swapgs` and the stack switch.
// A task switch CAN interleave once the dispatcher runs (that is
// the whole point of `yield`/`msg_recv`/`exit`) — which is why
// the GS pair is restored before the call, not after it. The
// per-CPU `user_rsp` scratch slot is live only between the two
// prologue instructions that use it (`mov gs:[8], rsp` and the
// `push gs:[8]`), both before the swap back, so no switch can
// ever see it half-written.
//
// The stack is forced 16-byte aligned before the `call` (`and
// rsp, -16`): the stub cannot know the caller's alignment, and
// the Rust dispatcher may use SSE. The saved registers sit above
// `rbp` and are untouched by the alignment or the call's return
// address — `rbp` itself survives the call (callee-saved), so
// `mov rsp, rbp` restores the frame afterwards.
//
// Ring 3 ONLY: `sysret` always returns to ring 3, so kernel code
// must never issue `syscall` (see the module docs). The stub
// assumes the caller came from ring 3.
// SAFETY: the stub below is the audited entry assembly; its
// register/stack contract is documented in the comment above it
// and pinned by the fast-syscall stub tests.
core::arch::global_asm!(
    ".text",
    ".globl syscall_entry_fast",
    "syscall_entry_fast:",
    // GS base <-> KernelGsBase: GS now points at SyscallGs.
    "swapgs",
    // Save the user rsp in the per-CPU scratch slot, then switch
    // to the running task's kernel stack top.
    "mov gs:[8], rsp",
    "mov rsp, gs:[0]",
    // The user rsp, onto the kernel stack (restored before sysret).
    "push qword ptr gs:[8]",
    // Save what the dispatcher may clobber and the user expects
    // back: the syscall arguments (rdi/rsi/rdx — the C-ABI shuffle
    // below overwrites them), the extra arguments (r8/r9/r10), and
    // rcx/r11, which hold the user RIP/RFLAGS for `sysret`.
    // rbx/rbp/r12-r15 are callee-saved: the Rust fn preserves them.
    // rax carries the syscall number in and the return value out.
    "push rdi",
    "push rsi",
    "push rdx",
    "push r8",
    "push r9",
    "push r10",
    "push rcx",
    "push r11",
    "mov rbp, rsp",
    // Syscall args, per the libc convention (rax = number, rdi =
    // a0, rsi = a1, rdx = a2), into C ABI order for the Rust
    // dispatcher (rdi = number, rsi = a0, rdx = a1, rcx = a2).
    // r10/r8/r9 (the 4th–6th Linux-convention args) are saved
    // above but not passed on: no RustOS syscall takes more than
    // three arguments, so the dispatcher never reads them.
    "mov rdi, rax",
    "mov rsi, [rbp + 56]",
    "mov rdx, [rbp + 48]",
    "mov rcx, [rbp + 40]",
    // GS back to the user base (0) BEFORE the dispatcher call:
    // the dispatcher can switch tasks (yield / msg_recv blocking)
    // or abandon the stub entirely (exit via `enter`), and a task
    // switched away or exited mid-syscall must leave the user GS
    // state behind — otherwise the next task's entry `swapgs`
    // inverts the pair and its first GS-relative store faults at
    // address 0x8 (the 2026-11-30 second Batch 12 boot fault: sh's
    // first `write` died at the stub's `mov gs:[8], rsp` while
    // hello was suspended in `yield` holding the kernel GS base).
    // No swap back is needed after the call: the epilogue touches
    // no GS-relative slot, and GS is already the user base here.
    "swapgs",
    "and rsp, -16",
    "call rustos_syscall_entry_fast",
    // Return value back into the saved rax slot is NOT needed:
    // rax already holds it, and the pops below restore every
    // other register. Just restore the frame.
    "mov rsp, rbp",
    "pop r11",
    "pop rcx",
    "pop r10",
    "pop r9",
    "pop r8",
    "pop rdx",
    "pop rsi",
    "pop rdi",
    // rsp now points at the saved user-rsp slot on the kernel
    // stack: restore the user rsp and return to ring 3 (RIP from
    // rcx, RFLAGS from r11 — both restored above). No `swapgs`
    // here: GS was already swapped back to the user base (0)
    // before the dispatcher call, so a task switched away or
    // exited mid-syscall leaves the correct user GS state behind
    // (see the pre-call `swapgs` above) — and `sysretq` returns
    // to ring 3 with GS base 0, `KernelGsBase` the struct.
    //
    // `sysretq`, NOT bare `sysret`: the 32-bit form (`sysretl`,
    // encoding `0f 07`) returns to compatibility mode (CS.L=0,
    // CS.D=1), and the user task's `ret` then pops 4 bytes of an
    // 8-byte return address — the next `ret` pops the leftover
    // zero half as its return address and jumps to RIP 0. That
    // is exactly the 2026-11-30 Batch 12 boot fault: hello died
    // with `#PF` (user task pid 2, rip 0x0, error 0x14) right
    // after its first fast trap. The 64-bit form (`48 0f 07`)
    // returns to 64-bit mode (CS.L=1), where `ret` pops the full
    // 8 bytes. Pinned by `stub_returns_with_sysretq` below.
    "mov rsp, [rsp]",
    "sysretq",
);

extern "C" {
    fn syscall_entry_fast();
}

/// Address of the `syscall`-instruction assembly stub, for LSTAR.
pub(crate) fn syscall_entry_fast_addr() -> VirtAddr {
    VirtAddr::new(syscall_entry_fast as *const () as u64)
}

// ---------------------------------------------------------------------
// ABI entry symbols
// ---------------------------------------------------------------------

/// Vector-0x80 Rust entry, called by the assembly stub above.
///
/// SAFETY: `no_mangle` is an ABI promise. The symbol name is the
/// one the stub calls, the signature is the stub's register
/// contract, and no other definition exists in the kernel.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn rustos_syscall_entry(number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    crate::syscall::rustos_syscall_entry_impl(number, a0, a1, a2)
}

/// `syscall`-instruction Rust entry, called by the fast stub.
///
/// SAFETY: as for `rustos_syscall_entry`; this is the unique
/// symbol the fast stub calls, with its register contract.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn rustos_syscall_entry_fast(number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    crate::arch::x86_64::fast_syscall::rustos_syscall_entry_fast_impl(number, a0, a1, a2)
}
