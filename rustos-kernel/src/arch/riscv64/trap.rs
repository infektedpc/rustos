//! The riscv64 trap handler (Phase 2 of the RISC-V port): `scause`
//! dispatch.
//!
//! The entry asm (`riscv_trap_entry`, in the binary crate — the
//! linker must definitely pull it in, like `_start`) saves all 32
//! registers into the `sscratch` trap frame and calls
//! [`riscv_trap_handler`] with the frame pointer. This module is the
//! Rust half: read `scause`, dispatch through the pure
//! [`dispatch_trap`](super::frame::dispatch_trap) (see `frame.rs`),
//! and act:
//!
//! * **Timer (cause 5):** re-arm, tick the *current hart's*
//!   scheduler, switch on `Preempt` — the re-arm happens *before*
//!   the switch (the x86 EOI-before-switch rule, one arch over: a
//!   suspended handler must not leave the next tick unprogrammed,
//!   or the timer wedges the moment the handler suspends).
//! * **External (cause 9):** PLIC claim/complete; UART0 (IRQ 10)
//!   drains RX (a keypress echoes — the external path, live).
//!   A virtio-input IRQ (Desktop Phase 1) acks + drains its
//!   device's events into the kernel input ring, bounded and
//!   silent (see `virtio_input::handle_input_irq`).
//!   Claimed on the trapping hart's own PLIC context (fix round
//!   10): only the boot hart enables `SEIE`, so only the boot
//!   hart takes an external interrupt in practice — but the
//!   handler never trusts a stored boot hart to decide that (the
//!   boot23 storm: `BOOT_HART` read stale, so the old decline
//!   never claimed and the PLIC re-asserted forever). A
//!   secondary that somehow lands here claims from its own
//!   (empty) context and sees nothing, instead of touching the
//!   boot hart's claim register. Once that context is empty the
//!   handler also claims the boot hart's context (the tp-misread
//!   case the video boot raised: the trap lands on the boot hart
//!   but `tp` reports another hart, so the pending line sits on
//!   the boot context) — no pending line is ever left unclaimed.
//! * **Ecall (8/9):** the syscall path (Phase 3): read the number
//!   from `a7` and the args from `a0`–`a2` through the HAL
//!   `TrapFrame` trait, call the shared dispatcher
//!   (`riscv_syscall_entry`), and write the return value back to
//!   `a0`. `sepc` was already advanced by 4 in `dispatch_trap`,
//!   so the program resumes after its `ecall`.
//! * **Page fault (12/13/15) or anything else:** a fault from a
//!   U-mode task kills only that task (print `scause`/`sepc`/
//!   `stval`, terminate with code -1 — the x86 fault-isolation
//!   rule, one arch over); a fault from S-mode is a kernel bug
//!   and halts, never a silent hang.
//!
//! `sscratch` discipline (the Batch 12 lesson, one register over):
//! `sscratch` holds the current task's trap-frame pointer. The
//! entry swaps it to get the pointer, saves the registers, then
//! restores `sscratch` to the frame pointer *before* calling this
//! handler — no arch state is held across the suspendable call
//! (the scheduler, below). `switch()`/`enter()` re-establish
//! `sscratch` from the incoming task's context, so a resumed task
//! finds its own frame again.

use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(target_arch = "riscv64"))]
use core::sync::atomic::AtomicUsize;

use rustos_hal::InterruptController;
use rustos_hal::TrapFrame;
use rustos_scheduler::TickOutcome;
use spin::Mutex;

use super::cadence::should_tick_print;
use super::console;
use super::frame::{dispatch_trap, RiscvTrapFrame, TrapOutcome};
use super::plic::{RiscvInterruptController, IRQ_UART0};
use super::smp::MAX_HARTS;
use super::tasks::{current_hart, scheduler, switch_to_task, TOTAL_TICKS};
use super::timer::RiscvTimer;
use super::RiscvCpu;
use crate::riscv_println;
use rustos_hal::Cpu;

// The trap entry, defined by the binary crate's assembly (see
// `src/riscv_entry.rs`): the linker pulls it in because this
// module references it.
#[cfg(target_arch = "riscv64")]
unsafe extern "C" {
    fn riscv_trap_entry();
}

/// The per-hart trap frames: what `sscratch` points at before
/// any task exists on that hart (the boot context's frame — each
/// hart's idle task keeps using its own, see `tasks.rs`). One
/// frame per hart (Phase 8): a single static was correct while
/// only hart 0 trapped, but two harts sharing one frame would
/// save one's registers over the other's. Statics in BSS,
/// zero-initialised.
pub static mut HART_TRAP_FRAMES: [RiscvTrapFrame; MAX_HARTS] =
    [RiscvTrapFrame::new(); MAX_HARTS];

/// The trap frame for `hart` (its idle task's frame — the
/// `sscratch` value that hart's boot context runs with).
pub fn hart_trap_frame(hart: usize) -> *mut RiscvTrapFrame {
    let hart = hart.min(MAX_HARTS - 1);
    unsafe { core::ptr::addr_of_mut!(HART_TRAP_FRAMES).cast::<RiscvTrapFrame>().add(hart) }
}

/// The PLIC, once the boot code has created it. `None` until
/// [`init_plic`] runs (before interrupts are enabled, so the
/// handler can never observe it half-built).
pub static PLIC: Mutex<Option<RiscvInterruptController>> = Mutex::new(None);

/// Whether an unexpected PLIC line has been reported already
/// (fix round 10 — see `log_unexpected_irq_once`).
static UNEXPECTED_IRQ_LOGGED: AtomicBool = AtomicBool::new(false);

/// Max PLIC claims per `handle_external` entry (fix round 2,
/// Symptom B): the claim loop used to run until the PLIC said
/// none, so a stuck line spun forever inside a trap handler with
/// interrupts off. 16 is far more than a real burst; anything
/// left pending re-asserts and is handled on the next entry.
pub const MAX_EXTERNAL_CLAIMS_PER_ENTRY: usize = 16;

/// Install `stvec` (direct mode: every trap goes to
/// `riscv_trap_entry`). Returns the entry address, for the boot
/// line. Direct mode is what RustOS wants (report §3): one entry,
/// the `scause` dispatch in Rust.
pub fn install_trap_entry() -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        let addr = riscv_trap_entry as *const () as usize;
        unsafe {
            core::arch::asm!("csrw stvec, {}", in(reg) addr);
        }
        addr
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        // Host: no `stvec` register; the trap entry address is
        // meaningless here (the host twin only drives
        // `handle_external`, never a real trap).
        0
    }
}

/// Point `sscratch` at `hart`'s trap frame. Called once per hart,
/// before any trap can occur on it (right after `stvec` is
/// installed on that hart). Also records the hart in the frame
/// itself (`hart_id`, offset 288): the trap entry loads `tp`
/// from it on every trap, so the kernel side of a trap always
/// runs with `tp` = this hart's id even when userspace has
/// clobbered `tp` as a scratch register.
pub fn set_hart_sscratch(hart: usize) {
    let addr = hart_trap_frame(hart) as usize;
    unsafe {
        (*hart_trap_frame(hart)).hart_id = hart.min(MAX_HARTS - 1);
    }
    // Host: no `sscratch` register; the frame's `hart_id` is the
    // part the host twin observes.
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("csrw sscratch, {}", in(reg) addr);
    }
    #[cfg(not(target_arch = "riscv64"))]
    let _ = addr;
}

/// Point `sscratch` at the boot hart's trap frame — the frame
/// for the REAL boot hart (`hart`, from the `a0` register in
/// `riscv_kernel_main`), not necessarily frame 0. Each hart's
/// trap frame is its own (see `HART_TRAP_FRAMES`): if the boot
/// hart's `sscratch` pointed at frame 0 while a secondary ran on
/// hart 0, two harts would save registers into one frame — the
/// fault class the Defect 3 analysis found (a saved `sp`/`a0`
/// overwritten by the other hart, resuming a print with a zeroed
/// UART base). Called once, by the boot hart, with interrupts off.
pub fn set_boot_sscratch(hart: usize) {
    set_hart_sscratch(hart);
}

/// Enable supervisor interrupts: `sie` gets STIE (timer) + SEIE
/// (external), then `sstatus.SIE`. Called last in the boot
/// sequence, after traps / timer / PLIC / tasks / MMU are all wired
/// — a tick landing earlier would take a handler that is not ready.
pub fn enable_interrupts() {
    #[cfg(target_arch = "riscv64")]
    {
        // sie bits: STIE = 1<<5, SEIE = 1<<9.
        const SIE_MASK: usize = (1 << 5) | (1 << 9);
        unsafe {
            core::arch::asm!("csrs sie, {}", in(reg) SIE_MASK);
        }
    }
    RiscvCpu::enable_interrupts();
}

/// Enable the timer interrupt only (Phase 8): `sie` gets STIE,
/// then `sstatus.SIE`. The secondary harts' enable — they never
/// claim the PLIC, so `SEIE` stays clear on them and an external
/// interrupt can never land on a hart whose PLIC context was
/// never programmed.
pub fn enable_timer_interrupt() {
    #[cfg(target_arch = "riscv64")]
    {
        // sie bit: STIE = 1<<5.
        const SIE_MASK: usize = 1 << 5;
        unsafe {
            core::arch::asm!("csrs sie, {}", in(reg) SIE_MASK);
        }
    }
    RiscvCpu::enable_interrupts();
}

/// Create the PLIC over `base`, initialise it, enable UART0's IRQ,
/// and arm the UART's own receive interrupt. Called once at boot,
/// before interrupts are enabled. `hart` is the boot hart (from
/// the `a0` register): the controller is programmed for that
/// hart's S-mode PLIC context (`2*hart+1`, via
/// `smp::plic_s_context`), so UART RX and virtio-input IRQs are
/// delivered when the boot hart is not 0 (Defect 1 blast radius:
/// with the old context-1 PLIC, a boot hart of 1 never saw an
/// external interrupt at all).
pub fn init_plic(base: usize, hart: usize) {
    let mut ctrl =
        RiscvInterruptController::new_for_context(base, super::smp::plic_s_context(hart));
    ctrl.init();
    ctrl.enable_irq(IRQ_UART0);
    *PLIC.lock() = Some(ctrl);
    console::enable_rx_interrupt();
}

/// Enable one more PLIC IRQ on the boot hart's S-mode context
/// (Desktop Phase 1): the virtio-input bring-up calls this for
/// each live input device's IRQ, after the device is installed — so an IRQ
/// can never fire for a device the handler does not know — and
/// before interrupts go on, so the enable cannot race a trap.
/// A no-op when the PLIC is not installed yet (it always is by
/// the time a device comes up — `init_plic` runs first).
pub fn enable_plic_irq(irq: u32) {
    if let Some(plic) = PLIC.lock().as_mut() {
        plic.enable_irq(irq);
    }
}

/// Read `scause` (the trap cause: bit 63 = interrupt, low bits =
/// the cause code).
fn read_scause() -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        let cause: usize;
        unsafe {
            core::arch::asm!("csrr {}, scause", out(reg) cause);
        }
        cause
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        // Host: no `scause` register; the host twin never drives
        // `riscv_trap_handler`, so the value is never read.
        0
    }
}

/// The host twin of `sscratch` (fix round 11): on the host there
/// is no CSR, so host tests set this to the frame a `handle_ecall`
/// would recover (see `set_sscratch_for_test`). On riscv64 the
/// live value is the CSR itself — this static does not exist
/// there.
#[cfg(not(target_arch = "riscv64"))]
static HOST_SSCRATCH: AtomicUsize = AtomicUsize::new(0);

/// Point the host `sscratch` twin at `frame`. Test-only: the host
/// has no CSR to write, so the recovery tests drive the twin
/// directly (the `RiscvCpu::set_hart_id` pattern, one file over).
/// Never called on the target.
#[cfg(test)]
fn set_sscratch_for_test(frame: *mut RiscvTrapFrame) {
    HOST_SSCRATCH.store(frame as usize, Ordering::SeqCst);
}

/// Read `sscratch`: the current task's trap-frame pointer, as
/// maintained by the trap entry and by `switch()`/`enter()` (both
/// re-establish it from the incoming `Context`'s `trap_frame`).
/// The authoritative frame pointer — see [`resolve_trap_frame`].
fn read_sscratch_frame() -> *mut RiscvTrapFrame {
    #[cfg(target_arch = "riscv64")]
    {
        let ptr: usize;
        unsafe {
            core::arch::asm!("csrr {}, sscratch", out(reg) ptr);
        }
        ptr as *mut RiscvTrapFrame
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        HOST_SSCRATCH.load(Ordering::Acquire) as *mut RiscvTrapFrame
    }
}

/// Re-derive the current task's trap-frame pointer from
/// `sscratch`, ignoring `_slot` — the frame pointer as reloaded
/// from the stack slot after the syscall dispatcher returns.
///
/// Fix round 11 (the boot24 fault): `handle_ecall` used to keep
/// using the `frame` reference past the `riscv_syscall_entry`
/// call, and the compiler spilled it to a stack slot (`0x20(sp)`)
/// across that call — a call that can suspend the task (a yield
/// switches stacks), and the on-box dumps proved the slot read
/// back as 0 (`scause=0x7 sepc=0x80205484 stval=0x50`: the
/// `set_syscall_return` store through a NULL frame pointer).
/// `sscratch` is maintained by the trap entry and by
/// `switch()`/`enter()` from the task's `Context`, so it still
/// points at this task's frame when the dispatcher returns —
/// even when the stack slot was zeroed. The slot argument exists
/// so the call site passes what the old code trusted, and so the
/// test below can pin that a NULL slot still recovers the real
/// frame; it is never dereferenced.
///
/// Returns `None` when `sscratch` itself is null — the fail-safe
/// the caller must halt on, never store through.
fn resolve_trap_frame(_slot: *mut RiscvTrapFrame) -> Option<*mut RiscvTrapFrame> {
    let ptr = read_sscratch_frame();
    if ptr.is_null() {
        None
    } else {
        Some(ptr)
    }
}

/// The Rust trap handler, called by `riscv_trap_entry` with the
/// trap-frame pointer in `a0`. Never returns on a fault (a
/// U-mode fault switches away to the next task inside
/// `exit_current_task`; an S-mode fault halts); on a timer /
/// external interrupt — or an `ecall` — it returns to the entry
/// asm, which restores the frame and `sret`s — possibly into
/// another task, if the tick preempted this one.
///
/// # Safety
///
/// `frame` must point at a valid, writable `RiscvTrapFrame` (the
/// one `sscratch` held on entry). Only the assembly entry calls
/// this, with exactly that pointer.
#[no_mangle]
pub unsafe extern "C" fn riscv_trap_handler(frame: *mut RiscvTrapFrame) {
    // Fix round 11: the entry asm always passes a real frame,
    // but a null here would be dereferenced blindly below — a
    // NULL `sscratch` (the same failure class as the boot24
    // ecall fault) must halt with a diagnostic, not fault
    // inside the fault path.
    if frame.is_null() {
        use core::fmt::Write;
        let _ = writeln!(
            console::Console,
            "riscv: FAULT null trap frame in riscv_trap_handler; halting"
        );
        RiscvCpu::halt();
    }
    let frame = unsafe { &mut *frame };
    let scause = read_scause();
    match dispatch_trap(frame, scause) {
        TrapOutcome::Timer => handle_timer(),
        TrapOutcome::External => handle_external(),
        TrapOutcome::Ecall => handle_ecall(frame),
        TrapOutcome::Fault { cause } => handle_fault(frame, scause, cause),
        TrapOutcome::UnknownInterrupt { cause } => {
            riscv_println!(
                "riscv: TRAP unknown interrupt scause={:#x} sepc={:#x}; halting",
                cause, frame.sepc
            );
            RiscvCpu::halt();
        }
        TrapOutcome::UnknownException { cause } => handle_fault(frame, scause, cause),
    }
}

/// One `ecall` from U-mode (Phase 3): the syscall path. The number
/// comes from `a7`, the args from `a0`–`a2`, the return value goes
/// back into `a0` — the HAL `TrapFrame` roles — and `sepc` was
/// already advanced by 4 in `dispatch_trap`, so the program
/// resumes after its `ecall`. The dispatcher is the shared one
/// (`crate::syscall::dispatch` through `riscv_syscall_entry`),
/// never a riscv fork of it.
///
/// Fix round 11: the return store does NOT use the `frame`
/// reference past the dispatcher call — see
/// [`resolve_trap_frame`]. The pre-dispatcher reads (number and
/// args, below) still use it: those happen before any switch can
/// corrupt the slot.
fn handle_ecall(frame: &mut RiscvTrapFrame) {
    let number = frame.syscall_number() as u64;
    let a0 = frame.syscall_arg(0) as u64;
    let a1 = frame.syscall_arg(1) as u64;
    let a2 = frame.syscall_arg(2) as u64;
    let ret = super::syscall::riscv_syscall_entry(number, a0, a1, a2);
    // The dispatcher call above can suspend this task (a yield
    // switches stacks), and the on-box boot24 dumps proved the
    // stack slot the compiler spills `frame` into reads back as
    // 0 afterwards — so re-derive the frame from `sscratch`
    // instead of trusting the reference past the call. A null
    // recovery is a kernel bug with no safe context to resume:
    // report lock-free and halt, never store through NULL.
    let Some(frame_ptr) = resolve_trap_frame(frame as *mut RiscvTrapFrame) else {
        use core::fmt::Write;
        let _ = writeln!(
            console::Console,
            "riscv: FAULT null trap frame in handle_ecall; halting"
        );
        RiscvCpu::halt();
    };
    unsafe { &mut *frame_ptr }.set_syscall_return(ret as usize);
}

/// A fault (page fault 12/13/15, or an unknown exception) — from
/// a U-mode task it kills only that task; from S-mode it halts.
///
/// The U-mode rule is the x86 fault-isolation rule, one arch over:
/// print `scause`/`sepc`/`stval` and the pid, terminate the task
/// with code -1 (its mailbox dies with it, init is notified when
/// one exists), and switch to the next Ready task — which never
/// returns here. A fault from S-mode is a kernel bug: there is no
/// safe context to resume, so print and halt. `sstatus.SPP`
/// (bit 8, saved in the frame) says which privilege the trap came
/// from — the trap entry saved it before calling this handler.
fn handle_fault(frame: &RiscvTrapFrame, scause: usize, cause: usize) {
    // `sstatus.SPP` (bit 8): 0 = the trap came from U-mode.
    const SPP_BIT: usize = 1 << 8;
    // Fix round 2 (Symptom B): the fault report goes out
    // LOCK-FREE, via `Console` (raw UART MMIO + best-effort
    // mirror — the same path the panic handler uses). The old
    // code reported via `riscv_println!`, which takes
    // `PRINT_LOCK`: a fault landing while any hart holds that
    // lock — most importantly a fault *inside* `print()` itself
    // — deadlocked the handler with no `FAULT` line ever
    // appearing, a silent hang. A fault report must never depend
    // on a lock the faulting context may hold.
    use core::fmt::Write;
    if frame.sstatus & SPP_BIT == 0 {
        let pid = super::interrupts::current_task_id()
            .map(|id| id.0)
            .unwrap_or(u64::MAX);
        let _ = writeln!(
            console::Console,
            "riscv: FAULT (user) pid {} scause={:#x} (cause {}) sepc={:#x} stval={:#x}; killing task",
            pid, scause, cause, frame.sepc, frame.stval
        );
        super::interrupts::exit_current_task(-1);
        // exit_current_task only returns when no task is left to
        // run (it switches away otherwise, never returning).
        RiscvCpu::halt();
    }
    let _ = writeln!(
        console::Console,
        "riscv: FAULT scause={:#x} (cause {}) sepc={:#x} stval={:#x}; halting",
        scause,
        cause,
        frame.sepc,
        frame.stval
    );
    // The register dump (lock-free, same path as the line above):
    // a kernel fault with only sepc/stval is nearly
    // undiagnosable — `ra` says where the kernel was going, `sp`
    // says whose stack it was on, `tp` says whether the hart id
    // was sane, `a7`/`a0`–`a2` say which syscall was in flight.
    // (Added while diagnosing the 0x40120 instruction fault that
    // cut shell sessions short after the prompt.) The frame
    // header line below pins the same fault's `sstatus` (SPP says
    // which mode the trap came from, SIE/SPIE say whether
    // interrupts were live), `kernel_sp` (a corrupted value here
    // points at a stack overflow into the frame — the frame sits
    // at the bottom of the 16 KiB kernel stack), and `hart_id`
    // (the `tp` the trap entry installed).
    let _ = writeln!(
        console::Console,
        "riscv: FAULT frame sstatus={:#x} kernel_sp={:#x} hart_id={:#x}",
        frame.sstatus, frame.kernel_sp, frame.hart_id
    );
    let r = &frame.regs;
    let _ = writeln!(
        console::Console,
        "riscv: FAULT regs ra={:#x} sp={:#x} gp={:#x} tp={:#x} t0={:#x} t1={:#x} t2={:#x} s0={:#x} s1={:#x}",
        r[1],
        r[2],
        r[3],
        r[4],
        r[5],
        r[6],
        r[7],
        r[8],
        r[9]
    );
    let _ = writeln!(
        console::Console,
        "riscv: FAULT regs a0={:#x} a1={:#x} a2={:#x} a3={:#x} a4={:#x} a5={:#x} a6={:#x} a7={:#x}",
        r[10],
        r[11],
        r[12],
        r[13],
        r[14],
        r[15],
        r[16],
        r[17]
    );
    let _ = writeln!(
        console::Console,
        "riscv: FAULT regs s2={:#x} s3={:#x} s4={:#x} s5={:#x} s6={:#x} s7={:#x} s8={:#x} s9={:#x} s10={:#x} s11={:#x} t3={:#x} t4={:#x} t5={:#x} t6={:#x}",
        r[18],
        r[19],
        r[20],
        r[21],
        r[22],
        r[23],
        r[24],
        r[25],
        r[26],
        r[27],
        r[28],
        r[29],
        r[30],
        r[31]
    );
    RiscvCpu::halt();
}

/// One timer interrupt: re-arm first, then tick the *current
/// hart's* scheduler, then switch on `Preempt`. The re-arm is
/// first so a suspended handler never leaves the next tick
/// unprogrammed (see the module docs). Every 1000th tick prints
/// (10 s at 100 Hz), plus once at tick 100 (1 s, the proof of
/// life) — fix round 5: the every-100th-tick line still scrolled
/// the shell prompt away. A tick line every 10 ms would flood
/// the serial log. The tick count is shared across harts
/// (`TOTAL_TICKS` is one atomic), so the line fires from
/// whichever hart crosses the multiple — and the line is tagged
/// with the hart that printed it, which is the per-hart proof:
/// on `-smp 4` the tick lines come from harts 0–3.
fn handle_timer() {
    RiscvTimer::arm_first();
    let outcome = {
        let mut sched = scheduler().lock();
        let outcome = sched.tick();
        TOTAL_TICKS.fetch_add(1, Ordering::Relaxed);
        outcome
    };
    let ticks = TOTAL_TICKS.load(Ordering::Relaxed);
    if should_tick_print(ticks) {
        riscv_println!("riscv: hart {} tick {}", current_hart(), ticks);
    }
    if let TickOutcome::Preempt(next) = outcome {
        switch_to_task(next);
    }
}

/// One external interrupt: claim until the PLIC says none, handle
/// each line, complete each line. UART0 drains RX (a keypress
/// echoes); a virtio-input IRQ (Desktop Phase 1) acks + drains
/// its device's events into the kernel input ring (bounded, no
/// print, no allocation — see `virtio_input::handle_input_irq`);
/// any other line is reported once and completed (a line that is
/// claimed and never completed stays in-service and never fires
/// again, so completing the unexpected is load-bearing, not
/// polite).
///
/// Fix round 10 (the boot23 storm): the claim goes through the
/// CURRENT hart's S-mode PLIC context
/// (`smp::plic_s_context(current_hart())`), never through a
/// stored boot hart. The old code declined whenever
/// `current_hart() != boot_hart()` and returned WITHOUT
/// claiming — and boot23's `BOOT_HART` read stale (0 while the
/// boot hart was 3), so every external interrupt declined, the
/// PLIC re-asserted the same line forever, and the log flooded
/// with hundreds of "unexpected, PLIC is boot-hart only" lines
/// until Joel Ctrl-C'd out. There is no decline anymore: a hart
/// only takes an external interrupt when its own context has an
/// enabled IRQ, so the hart that trapped is by construction the
/// hart whose context fired — claiming from it is always right,
/// and a secondary that somehow lands here claims from its own
/// (empty) context and sees nothing, instead of touching the
/// boot hart's claim register. The stored PLIC object keeps its
/// boot context for `init` / `enable_irq` (the enables are
/// programmed once, on the boot context); only the claim/complete
/// pair follows the trapping hart.
///
/// The boot-context fallback (below) covers the case the video
/// boot raised: the trap genuinely lands on the boot hart, but
/// `current_hart()` (tp, from the frame) misreads another hart's
/// id, so the pending IRQ sits on the boot context, not the
/// trapping hart's. Claiming only the trapping context would
/// leave it pending forever — a silent re-trap livelock instead
/// of a loud storm. So once the trapping context is empty, the
/// handler also claims the boot hart's context: the PLIC is
/// programmed for the boot context only, so it is the only other
/// context that can legitimately hold a pending line, and a claim
/// there is atomic (the PLIC hands the IRQ to one claimer — the
/// boot hart can never double-claim it). A secondary draining the
/// boot hart's UART line is harmless work (the bytes land in the
/// same ring), and it is strictly better than leaving the line
/// unclaimed.
fn handle_external() {
    let me = super::smp::plic_s_context(current_hart());
    let boot = super::smp::plic_s_context(super::tasks::boot_hart());
    let mut guard = PLIC.lock();
    let Some(plic) = guard.as_mut() else {
        return;
    };
    // Fix round 2 (Symptom B): the claim loop is bounded. It
    // used to run until the PLIC said none — a stuck line (a
    // device that keeps re-asserting, or a claim register that
    // never clears) would spin here forever, inside a trap
    // handler, with interrupts off. 16 claims per entry is far
    // more than a real burst; anything left pending re-asserts
    // and is handled on the next entry. The bound is TOTAL across
    // both contexts below (the trapping hart's, then the boot
    // hart's as a fallback).
    let mut claimed = 0usize;
    // Claim the trapping hart's context first (the genuine case:
    // the hart that trapped is the hart whose context fired);
    // fall through to the boot hart's context once it is empty
    // (the tp-misread case — see the doc comment above). Stop
    // when both are empty.
    let mut context = me;
    let mut tried_boot = me == boot;
    while claimed < MAX_EXTERNAL_CLAIMS_PER_ENTRY {
        let Some(irq) = plic.claim_in_context(context) else {
            if tried_boot {
                break;
            }
            tried_boot = true;
            context = boot;
            continue;
        };
        claimed += 1;
        match irq {
            IRQ_UART0 => {
                let _ = console::drain_rx();
            }
            other if super::virtio_input::handle_input_irq(other) => {}
            other => {
                log_unexpected_irq_once(other);
            }
        }
        plic.complete_in_context(context, irq);
    }
}

/// Report an unexpected PLIC line — at most once per boot (fix
/// round 10): the old code printed every unexpected claim, so a
/// stuck line re-firing on every entry flooded the log the same
/// way the boot23 decline did. The line is still claimed and
/// completed every time (see `handle_external`); only the print
/// is once.
fn log_unexpected_irq_once(irq: u32) {
    if !UNEXPECTED_IRQ_LOGGED.swap(true, Ordering::SeqCst) {
        riscv_println!(
            "riscv: PLIC unexpected irq {} (first occurrence; further occurrences silenced)",
            irq
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A fake PLIC MMIO window, the same shape as the `plic.rs`
    /// host tests' — but sized to cover context 7's claim register
    /// (0x207004, boot hart 3), not just context 3's.
    struct Window {
        regs: alloc::boxed::Box<[u32]>,
    }

    impl Window {
        fn new() -> Self {
            Self {
                regs: alloc::vec![0u32; 0x208008 / 4].into_boxed_slice(),
            }
        }

        fn base(&self) -> usize {
            self.regs.as_ptr() as usize
        }

        fn read(&self, offset: usize) -> u32 {
            self.regs[offset / 4]
        }

        fn write(&mut self, offset: usize, value: u32) {
            self.regs[offset / 4] = value;
        }
    }

    /// Claim / complete register offset for S-mode context `c`
    /// (`0x200004 + 0x1000*C`).
    const fn claim_offset(context: usize) -> usize {
        0x200004 + 0x1000 * context
    }

    #[test]
    fn external_interrupt_claimed_on_the_trapping_hart_despite_a_stale_boot_hart() {
        // Fix round 10 (boot23 storm): the boot hart was 3, but
        // `BOOT_HART` read 0 — the old `handle_external` declined
        // on `current_hart() != boot_hart()` and returned without
        // claiming, so the PLIC re-asserted the same line forever
        // and the log flooded with hundreds of "unexpected, PLIC
        // is boot-hart only" lines. The handler now claims from
        // the CURRENT hart's context and never consults
        // `boot_hart()`. One test drives both scenarios (UART +
        // unknown line) so the process-wide PLIC is initialised
        // exactly once — two tests would race on it.
        //
        // The stale read is forced explicitly: `BOOT_HART` is a
        // process-wide static shared with the other host tests,
        // so the test sets the boot23 condition itself instead of
        // assuming no other test recorded a boot hart first.
        crate::arch::riscv64::tasks::set_boot_hart_for_test(0);
        super::RiscvCpu::set_hart_id(3);
        assert_eq!(current_hart(), 3);

        let mut window = Window::new();
        init_plic(window.base(), 3);
        let _ = super::console::take_print_lines();

        // Phase 1 — UART0 (IRQ 10) pending on context 7's claim
        // register: the handler must claim it (the UART drain
        // runs), complete it there, and print no decline line.
        // The old code returned before either, leaving the drain
        // count untouched and the log holding the decline.
        window.write(claim_offset(7), IRQ_UART0);
        let drains_before = super::console::drain_rx_calls();
        handle_external();
        // The fake PLIC's claim register is plain memory (see the
        // `Window` note in `plic.rs`): a claim does NOT clear the
        // pending bit, and a complete writes the irq back — so the
        // bounded loop re-claims the same line until the
        // `MAX_EXTERNAL_CLAIMS_PER_ENTRY` bound stops it. On real
        // hardware the claim clears pending, so one UART IRQ is
        // one drain; here the count is the bound, which is itself
        // the point — a stuck line terminates instead of spinning
        // forever inside the trap handler. The assertion that
        // matters for the boot23 fix is that the drain ran at all
        // (the old code declined and drained zero times).
        assert_eq!(
            super::console::drain_rx_calls(),
            drains_before + MAX_EXTERNAL_CLAIMS_PER_ENTRY
        );
        assert_eq!(window.read(claim_offset(7)), IRQ_UART0);
        // Nothing was claimed from hart 0's context-1 register.
        assert_eq!(window.read(claim_offset(1)), 0);
        let lines = super::console::take_print_lines();
        assert!(
            !lines.iter().any(|l| l.contains("external interrupt (unexpected")),
            "storm decline line printed: {:?}",
            lines
        );

        // Phase 2 — an unknown line (27) presented twice: both
        // entries claim + complete it, but it is reported at most
        // once, and no decline line appears on either entry.
        let unknown = 27u32;
        window.write(claim_offset(7), unknown);
        handle_external();
        window.write(claim_offset(7), unknown);
        handle_external();
        assert_eq!(window.read(claim_offset(7)), unknown);
        let lines = super::console::take_print_lines();
        assert!(
            !lines.iter().any(|l| l.contains("external interrupt (unexpected")),
            "storm decline line printed: {:?}",
            lines
        );
        let unexpected: Vec<_> = lines
            .iter()
            .filter(|l| l.contains(&format!("unexpected irq {}", unknown)))
            .collect();
        assert!(
            unexpected.len() <= 1,
            "unexpected irq printed {} times: {:?}",
            unexpected.len(),
            lines
        );

        // Phase 3 — the tp-misread case the video boot raised
        // (boot hart 0, storm naming hart 3): the trap genuinely
        // lands on the boot hart, but `current_hart()` (tp, from
        // the frame) reports 3, so the pending IRQ sits on the
        // boot context (context 1), not the trapping hart's
        // (context 7). The handler must still claim + complete it
        // there — claiming only context 7 would leave the line
        // pending forever (a silent re-trap livelock instead of a
        // loud storm). Clear context 7 first so the trapping
        // context is genuinely empty, then present UART0 on
        // context 1: the drain must run and the complete must land
        // on context 1.
        window.write(claim_offset(7), 0);
        window.write(claim_offset(1), IRQ_UART0);
        let drains_before = super::console::drain_rx_calls();
        handle_external();
        // Same fake-register note as phase 1: the bounded loop
        // re-claims the stuck line up to the bound.
        assert_eq!(
            super::console::drain_rx_calls(),
            drains_before + MAX_EXTERNAL_CLAIMS_PER_ENTRY
        );
        assert_eq!(window.read(claim_offset(1)), IRQ_UART0);
        // And context 7 stayed empty — nothing was claimed from
        // the misread hart's context.
        assert_eq!(window.read(claim_offset(7)), 0);
        let lines = super::console::take_print_lines();
        assert!(
            !lines.iter().any(|l| l.contains("external interrupt (unexpected")),
            "storm decline line printed: {:?}",
            lines
        );
    }

    #[test]
    fn ecall_frame_recovery_ignores_a_null_stack_slot_and_fails_safe_on_null_sscratch() {
        // Fix round 11 (the boot24 fault): `handle_ecall` used to
        // store the syscall return through the frame pointer
        // reloaded from a stack slot after `riscv_syscall_entry`
        // returned — and on-box that slot read back as 0
        // (`scause=0x7 sepc=0x80205484 stval=0x50`), so the store
        // faulted through NULL. The recovery re-derives the frame
        // from `sscratch` instead. One test drives both phases so
        // the process-wide sscratch twin is not raced by a second
        // test (the PLIC test's one-test rule, one file over).
        //
        // Phase 1 — `sscratch` holds a real frame, the stack slot
        // is NULL: the recovery must return the real frame (the
        // fail-before: the old code used the slot directly and
        // would have stored through NULL).
        let mut frame = RiscvTrapFrame::new();
        frame.regs[10] = 0xAAAA;
        set_sscratch_for_test(&mut frame as *mut RiscvTrapFrame);
        let recovered = resolve_trap_frame(core::ptr::null_mut());
        assert_eq!(
            recovered,
            Some(&mut frame as *mut RiscvTrapFrame)
        );
        // The recovered pointer is usable: the return store lands
        // in the real frame's a0, not through NULL.
        unsafe {
            (*recovered.expect("recovered a frame")).set_syscall_return(9);
        }
        assert_eq!(frame.regs[10], 9);
        // A non-null slot is ignored the same way: the recovery
        // is authoritative from `sscratch`, not from the slot.
        let mut decoy = RiscvTrapFrame::new();
        let recovered = resolve_trap_frame(&mut decoy as *mut RiscvTrapFrame);
        assert_eq!(
            recovered,
            Some(&mut frame as *mut RiscvTrapFrame)
        );
        //
        // Phase 2 — `sscratch` itself is NULL: the recovery must
        // return None, so the caller halts instead of storing
        // through NULL.
        set_sscratch_for_test(core::ptr::null_mut());
        assert_eq!(resolve_trap_frame(core::ptr::null_mut()), None);
        assert_eq!(
            resolve_trap_frame(&mut decoy as *mut RiscvTrapFrame),
            None
        );
        // Leave the twin clean for the next test.
        set_sscratch_for_test(core::ptr::null_mut());
    }
}
