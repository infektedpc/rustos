/* Linker script for the RustOS userspace compositor, RISC-V
 * (Desktop Phase 2).
 *
 * The riscv64 kernel maps the program at COMPOSITOR_LAYOUT
 * (0x86000000, in RAM — the x86 base 0x1400000 is device space on
 * QEMU `virt`, not RAM) with user-accessible pages, so the
 * link-time addresses must be the addresses the program actually
 * runs at: a static PIE-less ELF whose segments the kernel loads
 * verbatim at their vaddr. ENTRY is _start: the kernel's `sret`
 * frame jumps there in U-mode. `*(.text._start)` is pinned first
 * for the same entry-determinism reason as the x86 script (Batch
 * 9: the entry drifted off the code base once before).
 *
 * The image region is 4 MiB (0x86000000–0x86400000): the
 * compositor's staging buffer lives in its BSS (~3 MiB for a full
 * 1024x768 frame) plus the shared surface-read/blit scratch
 * (~256 KiB) — the 64 KiB heap cannot hold either, so both are
 * statics, not heap allocations (see src/bin/compositor.rs).
 */
ENTRY(_start)

SECTIONS {
    . = 0x86000000;

    .text : {
        *(.text._start)
        *(.text .text.*)
    }

    .rodata : {
        *(.rodata .rodata.*)
    }

    .data : {
        *(.data .data.*)
    }

    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    }
}
