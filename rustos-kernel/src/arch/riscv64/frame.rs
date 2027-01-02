//! The riscv64 trap frame + the pure trap dispatcher (Phase 2 of
//! the RISC-V port).
//!
//! The frame is the register save layout the trap entry writes into
//! the `sscratch` frame: all 32 general registers, `sepc`,
//! `sstatus`, `stval`. `#[repr(C)]` so the entry asm's offsets
//! match the struct — the asm saves `regs[i]` at `i*8`, `sepc` at
//! 256, `sstatus` at 264, `stval` at 272, `kernel_sp` at 280, and
//! loads `tp` from `hart_id` at 288 — and the tests below pin
//! those offsets with `offset_of!`, so a field reorder that forgets
//! the asm fails a host test instead of saving registers into the
//! wrong slots.
//!
//! The dispatcher ([`dispatch_trap`]) is pure over the HAL
//! [`TrapFrame`] trait: it reads `scause`, classifies the trap, and
//! (for an `ecall`) advances `sepc` by 4 — no CSR access, no asm —
//! so host tests drive the real frame through it, the way Batch 12
//! tested the x86 stub. The hardware half (reading `scause`, the
//! fault print, the halt, the scheduler call) lives in `trap.rs`,
//! which only compiles for riscv64.

use rustos_hal::TrapFrame;

/// The riscv trap frame: the register save layout the trap entry
/// writes into `sscratch`'s frame.
///
/// Layout: all 32 general registers (`x0`–`x31`, with `x0` always
/// zero), `sepc` (the faulting/interrupted PC), `sstatus`, `stval`
/// (the faulting address on a page fault), `kernel_sp` (the
/// task's kernel-stack top, read by the trap entry for a U-mode
/// trap — Phase 3), and `hart_id` (the hart this frame belongs
/// to — the trap entry loads `tp` from it on every trap, so the
/// kernel side of a trap always runs with `tp` = the real hart
/// id even when userspace has clobbered `tp` as a scratch
/// register; see `RiscvCpu::hart_id`). The [`TrapFrame`] trait
/// reads the *roles* out of it: `a0`–`a7` are `x10`–`x17`, so the
/// syscall number is `regs[17]` (`a7`), the arguments are
/// `regs[10..16]` (`a0`–`a5`), and the return value goes back
/// into `regs[10]` (`a0`).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct RiscvTrapFrame {
    /// General registers `x0`–`x31`.
    pub regs: [usize; 32],
    /// Saved exception PC (`sepc`).
    pub sepc: usize,
    /// Saved supervisor status (`sstatus`).
    pub sstatus: usize,
    /// Trap value (`stval`): faulting address on a page fault.
    pub stval: usize,
    /// The task's kernel-stack top (offset 280). The trap entry
    /// switches `sp` to this when the trap came from U-mode
    /// (`sstatus.SPP` == 0): the Rust handler must never run on a
    /// user-controlled stack. Written by the kernel when the task
    /// is created, never by the entry asm (it only reads it);
    /// unused (0) for kernel tasks, which already run on their
    /// kernel stack.
    pub kernel_sp: usize,
    /// The hart this frame belongs to (offset 288). The trap
    /// entry loads `tp` from this slot on every trap, right after
    /// saving the interrupted context's `tp` into `regs[4]` — so
    /// a syscall from userspace runs its handler with `tp` = the
    /// hart id, not the userspace scratch value `tp` happened to
    /// hold (the compositor bug: rustc uses `tp` as a scratch
    /// register in userspace, so `current_hart()` read garbage
    /// and `current_pid()` returned 0). Written by the kernel
    /// when the frame is created (idle frames in
    /// `set_hart_sscratch`, worker frames in `create_worker`,
    /// user frames in `add_user_task`); a task never migrates
    /// harts, so the value never changes. Never written by the
    /// entry asm (it only reads it). 0 until set — a trap before
    /// setup cannot happen (no `stvec`/`sscratch` yet), and the
    /// boot hart is usually 0 anyway.
    pub hart_id: usize,
    /// Alignment padding (offset 296): keeps the struct — and
    /// the stack above it — 16-byte aligned. Must stay zero.
    pub _reserved: usize,
}

/// The `sstatus` value a user task is first entered with (Phase 3):
/// `SPIE` (bit 5 — interrupts enabled again on `sret`) and `SUM`
/// (bit 18 — the kernel may dereference validated user buffers,
/// the Phase 3 simplification over copyin/copyout page-table
/// walks). `SPP` is 0 (U-mode) and `SIE` is 0 (the `sret` takes
/// `SIE` from `SPIE`). The trap entry restores this value from the
/// frame on every return to the task, so a user task always runs
/// with `SUM` set — and the kernel side of every trap therefore
/// runs with `SUM` set too (a trap never changes `SUM`).
pub const USER_ENTRY_SSTATUS: usize = (1 << 5) | (1 << 18);

/// The `sstatus` value a kernel task's trap frame is pre-filled
/// with (fix round 3, defence-in-depth only): `SPIE` (bit 5),
/// `SPP` (bit 8 — S-mode, so an `sret` from this frame returns to
/// the kernel) and `SUM` (bit 18 — the kernel may dereference
/// validated user buffers). `SIE` is 0 (an `sret` takes `SIE`
/// from `SPIE`).
///
/// This fixes nothing on its own, and both investigators agree on
/// that: kernel tasks are entered by `switch()`/`ret`, never
/// `sret`, so nothing restores SIE from this value — the
/// per-task SIE save/restore in the riscv `switch()`/`enter()`
/// asm (`Context.sie`, 2026-12-27) is the real fix. The trap entry also overwrites a frame's
/// `sstatus` from the live CSR on every trap, so a virgin frame's
/// value is never actually read by the return path today. The
/// pre-fill only makes a virgin kernel frame self-describing, so
/// any future path that `sret`s from one returns to S-mode with
/// interrupts on instead of off.
pub const KERNEL_ENTRY_SSTATUS: usize = (1 << 5) | (1 << 8) | (1 << 18);

/// The trap frame's size in bytes: 38 `usize` slots (304 bytes),
/// so a frame buffer is 16-byte aligned (the kernel reserves this
/// much at the bottom of each task's stack).
pub const TRAP_FRAME_SIZE: usize = 304;

impl RiscvTrapFrame {
    /// A zeroed frame. `x0` stays zero by construction (the trap
    /// entry never writes it — the hardware hardwires it).
    pub const fn new() -> Self {
        Self {
            regs: [0; 32],
            sepc: 0,
            sstatus: 0,
            stval: 0,
            kernel_sp: 0,
            hart_id: 0,
            _reserved: 0,
        }
    }
}

impl Default for RiscvTrapFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl TrapFrame for RiscvTrapFrame {
    fn pc(&self) -> usize {
        self.sepc
    }

    fn set_pc(&mut self, pc: usize) {
        self.sepc = pc;
    }

    fn syscall_number(&self) -> usize {
        self.regs[17] // a7
    }

    fn syscall_arg(&self, i: usize) -> usize {
        self.regs.get(10 + i).copied().unwrap_or(0) // a0–a5
    }

    fn set_syscall_return(&mut self, value: usize) {
        self.regs[10] = value; // a0
    }

    fn fault_address(&self) -> usize {
        self.stval
    }
}

/// What the dispatcher decided the trap is. The handler in
/// `trap.rs` acts on it (tick the scheduler, claim the PLIC, halt
/// with a fault line); the dispatcher itself only classifies and
/// fixes up the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrapOutcome {
    /// Supervisor timer interrupt (cause 5): the scheduler tick.
    Timer,
    /// Supervisor external interrupt (cause 9): the PLIC.
    /// Cause 11 is the *machine* external interrupt — S-mode
    /// never sees it via `stvec`, so it stays
    /// [`TrapOutcome::UnknownInterrupt`].
    External,
    /// Environment call from U/S-mode (cause 8/9). `sepc` is
    /// already advanced by 4 (see [`dispatch_trap`]).
    Ecall,
    /// A page fault (cause 12/13/15): `sepc` + `stval` in the
    /// frame say where. `cause` is the raw `scause` (interrupt
    /// bit clear).
    Fault { cause: usize },
    /// An interrupt the kernel does not handle. `cause` is the
    /// raw `scause` (interrupt bit set).
    UnknownInterrupt { cause: usize },
    /// An exception the kernel does not handle. `cause` is the
    /// raw `scause` (interrupt bit clear).
    UnknownException { cause: usize },
}

/// Classify one trap and fix up the frame, purely.
///
/// `scause` bit 63 set = interrupt, clear = exception (report §3).
/// The `ecall` arm advances `sepc` by 4: `sepc` points *at* the
/// `ecall` instruction, so returning without advancing would
/// re-execute the syscall forever (the riscv version of the x86
/// `sysretq` foot-gun). Phase 2's handler reports a stray `ecall`
/// and halts — no userspace exists yet, so one is a bug worth
/// surfacing — but the advance is already correct here, and
/// Phase 3's real syscall path reuses it.
pub fn dispatch_trap<F: TrapFrame>(frame: &mut F, scause: usize) -> TrapOutcome {
    const INTERRUPT_BIT: usize = 1usize << 63;
    if scause & INTERRUPT_BIT != 0 {
        match scause & !INTERRUPT_BIT {
            5 => TrapOutcome::Timer,
            // Supervisor external interrupt (cause 9): the PLIC.
            // 11 is the MACHINE external interrupt code — S-mode
            // never sees it via stvec, so it must stay unknown
            // here (a UART keypress arrives as 9, and the old
            // 11 arm left it unhandled: `TRAP unknown interrupt
            // scause=0x8000000000000009` on-box, then halt).
            9 => TrapOutcome::External,
            _ => TrapOutcome::UnknownInterrupt { cause: scause },
        }
    } else {
        match scause {
            8 | 9 => {
                frame.set_pc(frame.pc() + 4);
                TrapOutcome::Ecall
            }
            12 | 13 | 15 => TrapOutcome::Fault { cause: scause },
            _ => TrapOutcome::UnknownException { cause: scause },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_matches_the_entry_asm_offsets() {
        // The trap entry asm saves regs[i] at i*8, sepc at 256,
        // sstatus at 264, stval at 272, reads the kernel stack
        // top at 280 for a U-mode trap, and loads tp from the
        // frame's hart id at 288 on every trap. A field reorder
        // that forgets the asm fails here, on the host, instead of
        // saving registers into the wrong slots on the box.
        assert_eq!(core::mem::size_of::<RiscvTrapFrame>(), 304);
        assert_eq!(core::mem::offset_of!(RiscvTrapFrame, regs), 0);
        assert_eq!(core::mem::offset_of!(RiscvTrapFrame, sepc), 256);
        assert_eq!(core::mem::offset_of!(RiscvTrapFrame, sstatus), 264);
        assert_eq!(core::mem::offset_of!(RiscvTrapFrame, stval), 272);
        assert_eq!(core::mem::offset_of!(RiscvTrapFrame, kernel_sp), 280);
        assert_eq!(core::mem::offset_of!(RiscvTrapFrame, hart_id), 288);
        assert_eq!(TRAP_FRAME_SIZE, 304);
    }

    #[test]
    fn trap_return_clears_sie_before_restoring_the_frame() {
        // Bug 2 (2026-12-26), pinned on the host: the trap
        // entry asm cannot execute here, so this test pins the
        // source, the same way the scheduler pins switch()'s
        // `csrsi`. The handler can return with SIE set
        // (switch()/enter() re-enable it, fix round 3); without
        // a `csrci sstatus, 2` as the first return-path
        // instruction, a timer interrupt mid-restore re-enters
        // trap entry against this task's own frame and
        // overwrites it (sepc = return-path PC, sstatus =
        // 0x40120 = KERNEL_ENTRY_SSTATUS, nested handler on
        // the restored user sp), and the outer restore srets
        // from the wreckage. The clear must sit between the
        // handler call and the first register restore; sret
        // re-enables interrupts from the frame's SPIE.
        let src = include_str!("../../riscv_entry.rs");
        let call = src
            .find("\"    call riscv_trap_handler\"")
            .expect("trap entry calls the handler");
        let after = &src[call..];
        let csrci = after
            .find("\"    csrci sstatus, 2\"")
            .expect("trap return must clear SIE before restoring");
        let first_restore = after
            .find("\"    ld ra, 8(t0)\"")
            .expect("trap return restores ra");
        assert!(
            csrci < first_restore,
            "csrci sstatus, 2 must precede the register restore"
        );
        // And nothing between the call and the clear may touch
        // the frame: only comment lines may intervene.
        let between = &after[..csrci];
        assert!(
            !between.contains("\"    ld ") && !between.contains("\"    sd "),
            "no frame access between handler return and the SIE clear"
        );
    }

    #[test]
    fn real_frame_register_roles() {
        // hello issues write(1, ...) on riscv: a7 = 1, a0 = 1,
        // a1 = buf, a2 = len; sepc points AT the ecall.
        let mut frame = RiscvTrapFrame::new();
        frame.regs[17] = 1; // a7 = write
        frame.regs[10] = 1; // a0 = fd
        frame.regs[11] = 0x400200; // a1 = buf
        frame.regs[12] = 13; // a2 = len
        frame.sepc = 0x400100;
        assert_eq!(frame.syscall_number(), 1);
        assert_eq!(frame.syscall_arg(0), 1);
        assert_eq!(frame.syscall_arg(1), 0x400200);
        assert_eq!(frame.syscall_arg(2), 13);
        assert_eq!(frame.pc(), 0x400100);
        // The ecall rule, through the real frame: sepc advances by
        // 4, or the program re-executes the syscall forever.
        frame.set_pc(frame.pc() + 4);
        assert_eq!(frame.pc(), 0x400104);
        // The return value goes back in a0.
        frame.set_syscall_return(13);
        assert_eq!(frame.regs[10], 13);
        // A page fault reports its address through stval.
        frame.stval = 0xdead000;
        assert_eq!(frame.fault_address(), 0xdead000);
    }

    #[test]
    fn user_entry_frame_values() {
        // What the kernel writes into a user task's frame before
        // its first `sret` (see `interrupts::add_user_task`): the
        // entry point in sepc, the user stack in regs[2] (sp), the
        // user sstatus (SPIE + SUM, SPP = U), and the kernel stack
        // top the trap entry switches to on a U-mode trap. The
        // `riscv_user_entry` stub reads exactly these four slots;
        // a wrong value here is a wrong privilege mode or a
        // handler running on a user stack, so the values are
        // pinned, not just the offsets.
        assert_eq!(USER_ENTRY_SSTATUS & (1 << 8), 0, "SPP must be U");
        assert_ne!(USER_ENTRY_SSTATUS & (1 << 5), 0, "SPIE must be set");
        assert_ne!(USER_ENTRY_SSTATUS & (1 << 18), 0, "SUM must be set");
        let mut frame = RiscvTrapFrame::new();
        frame.sepc = 0x8300_0000;
        frame.regs[2] = 0x833f_fff0; // user sp
        frame.sstatus = USER_ENTRY_SSTATUS;
        frame.kernel_sp = 0x8021_0000;
        assert_eq!(frame.pc(), 0x8300_0000);
        assert_eq!(frame.regs[2], 0x833f_fff0);
        assert_eq!(frame.kernel_sp, 0x8021_0000);
        // A fault from this frame is a U-mode fault (SPP == 0):
        // the handler kills only the task, it does not halt.
        assert_eq!(frame.sstatus & (1 << 8), 0);
    }

    #[test]
    fn kernel_entry_frame_values() {
        // Fix round 3 (defence-in-depth): what the kernel writes
        // into a kernel task's virgin trap frame (`create_worker`
        // and the idle boot frame in `init_hart_tasks`). SPIE so
        // an `sret` from it re-enables interrupts, SPP = S so an
        // `sret` returns to the kernel, SUM so the kernel may
        // dereference validated user buffers. SIE itself is 0 —
        // an `sret` takes SIE from SPIE. This pins the bits, not
        // the fix: the real fix is the per-task SIE save/restore
        // in the riscv `switch()`/`enter()` asm (2026-12-27; a
        // virgin kernel frame's
        // `sstatus` is overwritten by the trap entry on the first
        // trap, and kernel tasks are entered by `ret`, never
        // `sret` — see the `KERNEL_ENTRY_SSTATUS` doc comment).
        assert_eq!(KERNEL_ENTRY_SSTATUS, (1 << 5) | (1 << 8) | (1 << 18));
        assert_ne!(KERNEL_ENTRY_SSTATUS & (1 << 5), 0, "SPIE must be set");
        assert_ne!(KERNEL_ENTRY_SSTATUS & (1 << 8), 0, "SPP must be S");
        assert_ne!(KERNEL_ENTRY_SSTATUS & (1 << 18), 0, "SUM must be set");
        assert_eq!(KERNEL_ENTRY_SSTATUS & (1 << 1), 0, "SIE is taken from SPIE");
    }

    #[test]
    fn dispatcher_routes_timer_and_external() {
        let mut frame = RiscvTrapFrame::new();
        assert_eq!(
            dispatch_trap(&mut frame, (1usize << 63) | 5),
            TrapOutcome::Timer
        );
        assert_eq!(
            dispatch_trap(&mut frame, (1usize << 63) | 9),
            TrapOutcome::External
        );
        assert_eq!(
            dispatch_trap(&mut frame, (1usize << 63) | 1),
            TrapOutcome::UnknownInterrupt {
                cause: (1usize << 63) | 1
            }
        );
    }

    #[test]
    fn dispatcher_supervisor_external_is_nine_not_eleven() {
        // On-box regression (round 4): the operator pressed "h" (UART IRQ
        // 10 via the PLIC) and the log showed `riscv: TRAP unknown
        // interrupt scause=0x8000000000000009 sepc=0x80200088;
        // halting`. The dispatcher mapped 11 (the MACHINE
        // external code) to External; a supervisor external
        // interrupt — the only kind S-mode ever sees via stvec —
        // is code 9. Drive the real `dispatch_trap` with the
        // exact on-box scause values.
        let mut frame = RiscvTrapFrame::new();
        assert_eq!(
            dispatch_trap(&mut frame, 0x8000_0000_0000_0009),
            TrapOutcome::External
        );
        // The machine code must stay unknown in S-mode.
        assert_eq!(
            dispatch_trap(&mut frame, 0x8000_0000_0000_000B),
            TrapOutcome::UnknownInterrupt {
                cause: 0x8000_0000_0000_000B
            }
        );
        // The neighbours are untouched: timer (5) still routes,
        // and cause 9 as an *exception* (interrupt bit clear) is
        // still the S-mode ecall, not an interrupt — the bit
        // distinguishes them.
        assert_eq!(
            dispatch_trap(&mut frame, (1usize << 63) | 5),
            TrapOutcome::Timer
        );
        frame.sepc = 0x400100;
        assert_eq!(dispatch_trap(&mut frame, 9), TrapOutcome::Ecall);
        assert_eq!(frame.sepc, 0x400104);
        assert_eq!(dispatch_trap(&mut frame, 8), TrapOutcome::Ecall);
    }

    #[test]
    fn dispatcher_advances_sepc_on_ecall() {
        let mut frame = RiscvTrapFrame::new();
        frame.sepc = 0x400100;
        frame.regs[17] = 1; // a7 = write
        assert_eq!(dispatch_trap(&mut frame, 8), TrapOutcome::Ecall);
        // sepc advanced by 4 through the real dispatcher, on the
        // real frame — the Batch 12 stub test, one arch over.
        assert_eq!(frame.sepc, 0x400104);
        // An S-mode ecall (cause 9) dispatches the same way.
        assert_eq!(dispatch_trap(&mut frame, 9), TrapOutcome::Ecall);
        assert_eq!(frame.sepc, 0x400108);
    }

    #[test]
    fn dispatcher_routes_faults_and_unknown_exceptions() {
        let mut frame = RiscvTrapFrame::new();
        frame.sepc = 0x8020_1000;
        frame.stval = 0xdead000;
        for cause in [12usize, 13, 15] {
            assert_eq!(
                dispatch_trap(&mut frame, cause),
                TrapOutcome::Fault { cause }
            );
        }
        // A fault does not move sepc (the faulting instruction is
        // the one to report, not to skip).
        assert_eq!(frame.sepc, 0x8020_1000);
        assert_eq!(frame.fault_address(), 0xdead000);
        assert_eq!(
            dispatch_trap(&mut frame, 2),
            TrapOutcome::UnknownException { cause: 2 }
        );
    }
}
