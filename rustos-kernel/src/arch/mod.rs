//! Kernel architecture backends (Phase 0 of the RISC-V port).
//!
//! The kernel is one crate; its arch code lives in one module per
//! target, selected by `#[cfg(target_arch)]`. The alternative — a
//! separate kernel crate per arch — doubles the kernel's maintenance
//! surface for no benefit at this scale; modules are enough until
//! the kernel gets much bigger (report §7).
//!
//! * `x86_64` — the code as it boots today (GDT, IDT, fast
//!   `syscall` entry, VGA, serial, paging, AHCI disk, userspace
//!   loader, framebuffer console): relocated into `arch/x86_64/`,
//!   not rewritten. `lib.rs` re-exports it at the crate root, so
//!   every existing `crate::interrupts::…` / `rustos_kernel::…`
//!   path keeps working.
//! * `riscv64` — the RISC-V backend: Phase 1 boot (OpenSBI
//!   `_start`, UART console, DTB parse), Phase 2 traps
//!   (`stvec`, the trap entry, Sstc/SBI-TIME timer, PLIC driver,
//!   riscv context switch, heap, Sv39 identity map) and the
//!   scheduler-driven kernel tasks. Its syscalls are Phase 3.
//!
//! Three of its modules are pure enough to compile on the host too
//! (no CSR access, no riscv asm) — the trap frame + dispatcher
//! (`riscv64_frame`), the userspace address plan (`riscv64_layout`),
//! the PLIC register math (`riscv64_plic`), the timer deadline math
//! (`riscv64_timer`), and the per-pid user regions (`riscv64_regions`)
//! — so `cargo test` drives the same files the kernel runs, and a layout/offset/dispatch drift fails a host test instead of wedging a boot. The riscv64 module above is the
//! real home; these `#[path]` aliases are the host-test twins.

#[cfg(target_arch = "x86_64")]
pub mod x86_64;

#[cfg(target_arch = "riscv64")]
pub mod riscv64;

#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/cadence.rs"]
pub mod riscv64_cadence;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/disk.rs"]
pub mod riscv64_disk;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/gpu.rs"]
pub mod riscv64_gpu;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/frame.rs"]
pub mod riscv64_frame;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/input.rs"]
pub mod riscv64_input;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/layout.rs"]
pub mod riscv64_layout;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/net.rs"]
pub mod riscv64_net;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/plic.rs"]
pub mod riscv64_plic;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/regions.rs"]
pub mod riscv64_regions;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/smp.rs"]
pub mod riscv64_smp;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/timer.rs"]
pub mod riscv64_timer;
#[cfg(all(test, not(target_arch = "riscv64")))]
#[path = "riscv64/virtio_input.rs"]
pub mod riscv64_virtio_input;
/// Host-test twins of the riscv64 task + trap path (fix round 10):
/// the real `tasks.rs`, `interrupts.rs` and `trap.rs` — plus the
/// modules they touch — compiled under their real names inside a
/// host-only `riscv64` module, so every `super::X` inside them
/// resolves exactly as on the target. The hardware pieces get
/// host shims below (`console`, `RiscvCpu`, `userspace`,
/// `syscall`): the trap entry's CSR writes, the UART MMIO and the
/// SBI calls do not exist on the host, so the shims record what a
/// test needs to observe (prints, UART drains) and no-op the
/// rest. The existing top-level `riscv64_*` twins stay as they
/// are; this module is the one that wires the task/trap files
/// together, which no single-file twin can do.
#[cfg(all(test, not(target_arch = "riscv64")))]
pub mod riscv64 {
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[path = "frame.rs"]
    pub mod frame;
    #[path = "cadence.rs"]
    pub mod cadence;
    #[path = "smp.rs"]
    pub mod smp;
    #[path = "plic.rs"]
    pub mod plic;
    #[path = "regions.rs"]
    pub mod regions;
    #[path = "timer.rs"]
    pub mod timer;
    #[path = "input.rs"]
    pub mod input;
    #[path = "gpu.rs"]
    pub mod gpu;
    #[path = "virtio_input.rs"]
    pub mod virtio_input;
    #[path = "tasks.rs"]
    pub mod tasks;
    #[path = "interrupts.rs"]
    pub mod interrupts;
    #[path = "trap.rs"]
    pub mod trap;

    /// Host console shim: the real console writes UART0 MMIO,
    /// which does not exist on the host. Prints are recorded (see
    /// `take_print_lines`) so host tests can assert on what the
    /// kernel printed — in particular that the boot23 storm line
    /// never appears — and the UART drain is counted (see
    /// `drain_rx_calls`), so a test can prove a claimed IRQ was
    /// actually handled. `Console` discards: fault reports are
    /// not driven on the host.
    pub mod console {
        use core::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        /// Lines printed since the last drain, in order.
        static PRINT_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        /// Times the UART drain has run since boot.
        static DRAIN_RX_CALLS: AtomicUsize = AtomicUsize::new(0);

        /// Record a formatted print (the `riscv_print!` /
        /// `riscv_println!` target on the host).
        pub fn print(args: core::fmt::Arguments) {
            let line = std::format!("{}", args);
            if let Ok(mut lines) = PRINT_LINES.lock() {
                lines.push(line);
            }
        }

        /// Take all recorded lines since the last take, in order.
        pub fn take_print_lines() -> Vec<String> {
            match PRINT_LINES.lock() {
                Ok(mut lines) => std::mem::take(&mut *lines),
                Err(_) => Vec::new(),
            }
        }

        /// How many times the UART drain has run.
        pub fn drain_rx_calls() -> usize {
            DRAIN_RX_CALLS.load(Ordering::SeqCst)
        }

        /// Arm the UART's receive interrupt: no UART on the host.
        pub fn enable_rx_interrupt() {}

        /// Drain the UART RX ring: no UART on the host, so nothing
        /// is ever waiting — but the call is counted, because the
        /// trap test proves a claimed UART IRQ reaches this drain.
        pub fn drain_rx() -> usize {
            DRAIN_RX_CALLS.fetch_add(1, Ordering::SeqCst);
            0
        }

        /// Lock-free console for fault reports: discards on host.
        pub struct Console;

        impl core::fmt::Write for Console {
            fn write_str(&mut self, _s: &str) -> core::fmt::Result {
                Ok(())
            }
        }
    }

    /// Host twin of the `riscv_print!` macro (real one:
    /// `arch::riscv64::console`, `#[macro_export]` — the real
    /// console is not compiled on the host, so this twin is the
    /// only definition here; on the target only the real one
    /// exists). Same expansion, so call sites are identical.
    #[macro_export]
    macro_rules! riscv_print {
        ($($arg:tt)*) => ($crate::arch::riscv64::console::print(format_args!($($arg)*)));
    }

    /// Host twin of the `riscv_println!` macro (see
    /// `riscv_print!` above).
    #[macro_export]
    macro_rules! riscv_println {
        () => ($crate::riscv_print!("\n"));
        ($($arg:tt)*) => ($crate::riscv_print!("{}\n", format_args!($($arg)*)));
    }

    /// Host `RiscvCpu` shim: the real one reads `tp` and touches
    /// `sstatus` — neither exists on the host. The hart id lives
    /// in the same `HART_ID` static the real `mod.rs` keeps for
    /// its host fallback, so a host test sets it with
    /// `set_hart_id` exactly as the boot code does; interrupt
    /// masking is a no-op (host tests are single-threaded);
    /// `halt` panics instead of parking forever.
    pub struct RiscvCpu;

    static HART_ID: AtomicUsize = AtomicUsize::new(usize::MAX);

    impl RiscvCpu {
        /// Save the hart id, as `_start` / the secondary entry do.
        pub fn set_hart_id(hart_id: usize) {
            HART_ID.store(hart_id, Ordering::Release);
        }
    }

    impl rustos_hal::Cpu for RiscvCpu {
        fn interrupts_enabled() -> bool {
            false
        }

        fn disable_interrupts() {}

        fn enable_interrupts() {}

        fn halt() -> ! {
            panic!("RiscvCpu::halt on host");
        }

        fn hart_id() -> usize {
            HART_ID.load(Ordering::Acquire)
        }
    }

    /// Host userspace shim: the real loader maps ELF segments
    /// through the Sv39 MMU, which does not exist on the host.
    /// The host twin only needs the `LoadedUserProgram` shape
    /// `add_user_task` consumes and a real region table for the
    /// registration to land in — the pid allocation the tests pin
    /// never looks at the mappings.
    pub mod userspace {
        use alloc::vec::Vec;
        use spin::Mutex;

        /// A loaded userspace program — the same fields the real
        /// loader fills (see `riscv64/userspace.rs`).
        pub struct LoadedUserProgram {
            /// The ELF entry point (`e_entry`).
            pub entry: u64,
            /// Initial user `sp`.
            pub user_rsp: u64,
            /// Heap base handed to the program.
            pub heap_base: u64,
            /// Heap size handed to the program.
            pub heap_size: usize,
            /// Number of `PT_LOAD` segments mapped.
            pub segments: usize,
            /// The task's own Sv39 root table, physical address.
            pub satp_root: usize,
            /// The mapped user regions (segments, stack, heap).
            pub regions: Vec<(u64, u64)>,
        }

        static USER_REGIONS: Mutex<super::regions::UserRegions> =
            Mutex::new(super::regions::UserRegions::new());

        /// Register `pid`'s mapped regions, as the real loader
        /// glue does.
        pub fn register_user_regions(pid: u64, regions: &[(u64, u64)]) {
            USER_REGIONS.lock().register_all(pid, regions);
        }
    }

    /// Host syscall-entry shim: the real entry runs the shared
    /// dispatcher over the drivers, which the host twin does not
    /// wire up. The trap twin only needs the symbol to exist so
    /// `handle_ecall` compiles; it answers `-ENOSYS`, the same
    /// answer the kernel gives a syscall it cannot serve.
    pub mod syscall {
        pub fn riscv_syscall_entry(_number: u64, _a0: u64, _a1: u64, _a2: u64) -> u64 {
            crate::syscall::ERR_NOSYS as u64
        }
    }
}
