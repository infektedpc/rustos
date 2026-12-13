//! The kernel's audited layer: the only library module allowed to
//! contain `unsafe` code.
//!
//! The crate root denies `unsafe_code` everywhere else. This module
//! tree is explicitly allowed, and every operation here is a narrow,
//! domain-named wrapper around one hardware, memory, or context
//! invariant. Callers outside this layer establish the provenance
//! named by the wrapper (for example, a DTB virtio slot, a mapped
//! MMIO page, a validated user buffer, or a scheduler-owned task
//! stack); they do not perform the raw operation themselves.
//!
//! Rules for adding to this layer:
//!
//! * Prefer a wrapper named for the kernel object and provenance,
//!   not a generic raw-pointer helper.
//! * Keep the wrapper as small as the operation it audits. Policy,
//!   parsing, scheduling decisions, and error handling stay outside.
//! * Every `unsafe` block, function, implementation, extern block,
//!   and `global_asm!` gets a nearby `// SAFETY:` comment stating
//!   the invariant that makes it sound.
//! * Do not add an `allow(unsafe_code)` anywhere else. If a new
//!   operation cannot be expressed here, that is a design finding
//!   to report, not a reason to scatter another exception.
//!
//! The binary crate has one additional audited entry module,
//! `src/riscv_entry.rs`, because its `_start` and trap-entry
//! assembly must live in the binary crate for the linker to pull
//! them in. See `UNSAFE.md` in this crate for the full inventory.

#[cfg(any(target_arch = "riscv64", test))]
pub(crate) mod riscv64;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x86_64;

#[cfg(any(target_arch = "riscv64", test))]
use alloc::boxed::Box;
#[cfg(any(target_arch = "riscv64", test))]
use rustos_fb::{FrameBufferInfo, Framebuffer};
use rustos_libc::StartInfo;
use rustos_scheduler::{Context, Scheduler, Task, TaskId};
use rustos_storage::ahci::Mmio;

/// A 32-bit MMIO register block.
///
/// The base is established by the constructor's provenance: either
/// a DTB-described virtio-mmio slot covered by the identity map, or
/// a page the x86 memory code has just mapped as MMIO. Register
/// offsets come from the device drivers, which only address the
/// registers defined for their device.
pub(crate) struct Mmio32 {
    base: *mut u8,
}

impl Mmio32 {
    /// MMIO for a virtio slot described by the device tree and
    /// covered by the riscv identity map's device megapages.
    #[cfg(any(target_arch = "riscv64", test))]
    pub(crate) fn virtio_from_dtb(base: usize) -> Self {
        Self {
            base: base as *mut u8,
        }
    }

    /// MMIO for a device page that has just been mapped identity
    /// as MMIO by the x86 memory code.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn mapped(base: u64) -> Self {
        Self {
            base: base as *mut u8,
        }
    }
}

impl Mmio for Mmio32 {
    fn read_u32(&mut self, offset: u32) -> u32 {
        // SAFETY: the constructor's provenance guarantees `base`
        // is a mapped MMIO register block, and the driver supplies
        // a dword register offset inside that block.
        unsafe { core::ptr::read_volatile((self.base as *const u32).add((offset / 4) as usize)) }
    }

    fn write_u32(&mut self, offset: u32, value: u32) {
        // SAFETY: as for `read_u32`; volatile so the write reaches
        // the device and is never elided or reordered.
        unsafe {
            core::ptr::write_volatile((self.base as *mut u32).add((offset / 4) as usize), value)
        }
    }
}

// SAFETY: each MMIO block is owned by one driver and reached only
// through that driver's lock or single-flight polling path. The
// pointer never escapes the driver, and the mapping lives for the
// kernel's lifetime.
unsafe impl Send for Mmio32 {}

/// Read one byte from a memory-mapped device register.
#[cfg(target_arch = "riscv64")]
pub(crate) fn mmio_read_u8(base: usize, offset: usize) -> u8 {
    // SAFETY: callers pass the fixed UART/PLIC-style device bases
    // established at boot and a register offset inside that device.
    unsafe { core::ptr::read_volatile((base + offset) as *const u8) }
}

/// Write one byte to a memory-mapped device register.
#[cfg(target_arch = "riscv64")]
pub(crate) fn mmio_write_u8(base: usize, offset: usize, value: u8) {
    // SAFETY: as for `mmio_read_u8`; volatile so the write reaches
    // the device.
    unsafe { core::ptr::write_volatile((base + offset) as *mut u8, value) }
}

/// Read one dword from a memory-mapped device register block.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn mmio_read_u32(base: usize, offset: usize) -> u32 {
    // SAFETY: callers pass a boot-established device base (the
    // PLIC) and a dword register offset inside it.
    unsafe { core::ptr::read_volatile((base + offset) as *const u32) }
}

/// Write one dword to a memory-mapped device register block.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn mmio_write_u32(base: usize, offset: usize, value: u32) {
    // SAFETY: as for `mmio_read_u32`; volatile so the write reaches
    // the device.
    unsafe { core::ptr::write_volatile((base + offset) as *mut u32, value) }
}

/// Borrow a syscall input buffer after `syscall::checked_buf` has
/// rejected null and, for user callers, anything outside the
/// caller's mapped user regions.
pub(crate) fn validated_user_slice(ptr: u64, len: usize) -> &'static [u8] {
    // SAFETY: the dispatcher validated `[ptr, ptr + len)` before
    // calling here; kernel callers pass kernel-owned buffers, and
    // user callers are checked against their mapped regions with
    // SUM set on riscv. The slice is used only for this syscall.
    unsafe { core::slice::from_raw_parts(ptr as *const u8, len) }
}

/// Borrow a syscall output buffer after
/// `syscall::checked_buf_mut` has applied the same validation as
/// [`validated_user_slice`].
pub(crate) fn validated_user_slice_mut(ptr: u64, len: usize) -> &'static mut [u8] {
    // SAFETY: as for `validated_user_slice`; the dispatcher holds
    // the only mutable borrow for the duration of the syscall.
    unsafe { core::slice::from_raw_parts_mut(ptr as *mut u8, len) }
}

/// Borrow the bootloader's ramdisk image for the install copy.
pub(crate) fn bootloader_ramdisk_slice(addr: u64, len: usize) -> &'static [u8] {
    // SAFETY: `addr`/`len` come directly from the bootloader's
    // `BootInfo` ramdisk fields, and `fs::install_ramdisk` copies
    // the image into kernel heap before anything else can reuse
    // the bootloader mapping.
    unsafe { core::slice::from_raw_parts(addr as *const u8, len) }
}

/// Build a framebuffer over a device-owned pixel buffer.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn device_framebuffer(
    pixels: *mut u32,
    pixel_count: usize,
    info: FrameBufferInfo,
) -> Option<Framebuffer> {
    // SAFETY: callers pass the virtio-gpu driver's framebuffer
    // pointer and pixel count, or a test buffer that outlives the
    // framebuffer; the terminal is the only writer afterwards.
    unsafe { Framebuffer::new(pixels, pixel_count, info) }
}

/// Borrow a device framebuffer's pixels for one blit while the
/// caller holds the GPU lock.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn device_framebuffer_pixels_mut(ptr: usize, len: usize) -> &'static mut [u32] {
    // SAFETY: `ptr`/`len` are the recorded virtio-gpu framebuffer
    // address and `width * height`; the caller holds the GPU lock,
    // so no other live reference aliases the pixels during the blit.
    unsafe { core::slice::from_raw_parts_mut(ptr as *mut u32, len) }
}

/// Copy one ELF segment's file bytes into its mapped user pages
/// and zero the BSS tail.
pub(crate) fn copy_segment_and_zero_bss(
    file: &[u8],
    file_offset: usize,
    dest: u64,
    file_len: usize,
    bss_len: usize,
) {
    // SAFETY: the loader validated the segment against the ELF
    // image and mapped `[dest, dest + file_len + bss_len)` as
    // writable user pages in the task's root before calling here;
    // the source and destination do not overlap.
    unsafe {
        core::ptr::copy_nonoverlapping(file.as_ptr().add(file_offset), dest as *mut u8, file_len);
        core::ptr::write_bytes((dest as *mut u8).add(file_len), 0, bss_len);
    }
}

/// Write the startup handshake onto a new user task's stack.
pub(crate) fn write_start_info(user_rsp: u64, info: StartInfo) {
    // SAFETY: `user_rsp` is inside the initial user stack the
    // loader just mapped writable, at the layout's StartInfo slot.
    unsafe { core::ptr::write(user_rsp as *mut StartInfo, info) }
}

/// Leak a zeroed, aligned task buffer directly from the heap.
///
/// This exists because materialising a 16 KiB task buffer on the
/// boot/secondary stack overflowed it in debug builds. The type
/// must be a byte-buffer shape for which all-zero is valid; both
/// callers use `#[repr(align(16))]` wrappers around `[u8; N]`.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn leak_zeroed_task_buffer<T>() -> &'static mut T {
    // SAFETY: `new_zeroed` initializes every byte, and the only
    // instantiations are aligned byte-buffer wrappers, for which
    // the all-zero value is valid.
    Box::leak(unsafe { Box::<T>::new_zeroed().assume_init() })
}

/// The usable stack pointer above a task buffer's trap frame.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn task_stack_above_trap_frame(base: *mut u8, trap_frame_size: usize) -> *mut u8 {
    // SAFETY: `base` is the leaked task buffer, whose first
    // `trap_frame_size` bytes are reserved for the trap frame and
    // whose remaining bytes are the task's kernel stack.
    unsafe { base.add(trap_frame_size) }
}

/// Prepare a task's initial stack so the first switch lands in
/// `entry`.
pub(crate) fn prepare_task_stack(stack: *mut u8, stack_size: usize, entry: fn()) -> Option<u64> {
    // SAFETY: callers pass a leaked, task-owned stack buffer that
    // stays alive for the task's lifetime and is not in use yet.
    unsafe { Task::prepare_stack(stack, stack_size, entry) }
}

/// Take the scheduler's context pointers for a switch to `next`.
///
/// The caller must finish the scheduler bookkeeping, drop the
/// scheduler lock, and switch before mutating the scheduler again;
/// every call site follows that lock discipline.
pub(crate) fn context_switch_pointers(
    scheduler: &mut Scheduler,
    next: TaskId,
) -> Option<(*mut Context, *const Context)> {
    // SAFETY: the pointers borrow the scheduler's task list; the
    // call sites do not mutate the list between taking them and
    // switching, and they check for a null `from` before switching.
    unsafe { scheduler.context_switch(next) }
}

/// Switch register contexts from the outgoing task to the
/// incoming task.
pub(crate) fn switch_context(from: *mut Context, to: *const Context) {
    // SAFETY: `from`/`to` came from `context_switch_pointers`
    // under the scheduler lock, `from` was checked non-null, the
    // bookkeeping is done, and the lock has been dropped.
    unsafe { rustos_scheduler::switch(from, to) }
}

/// Enter the incoming task's context without saving the current
/// one. The outgoing task is finished and never resumes.
pub(crate) fn enter_context(to: *const Context) -> ! {
    // SAFETY: `to` points at the next task's context in the
    // scheduler's task list; the outgoing task has been marked
    // terminated, the bookkeeping is done, and the lock dropped.
    unsafe { rustos_scheduler::enter(to) }
}
