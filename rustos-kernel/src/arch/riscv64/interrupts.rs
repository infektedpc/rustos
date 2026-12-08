//! The riscv64 task state (Phase 3 of the RISC-V port): the
//! `crate::interrupts::…` surface the shared modules call into,
//! mirroring `arch::x86_64::interrupts` — but the riscv half is
//! small, because the hardware side (the IDT, the GDT/TSS, the
//! `syscall` MSRs, the PIC/APIC, the PS/2 ring) does not exist
//! here. What lives here:
//!
//! * the task-state queries the dispatcher needs (`timer_ticks`,
//!   `current_task_id`, `current_task_is_user`, the fd helpers),
//! * the scheduler operations the dispatcher and the trap handler
//!   need (`scheduler_yield`, `scheduler_block_ipc`, `ipc_wake`,
//!   `exit_current_task`),
//! * the init registration (`set_init_pid` / `notify_init_of_exit`,
//!   a no-op until a Phase 4 init registers),
//! * [`IrqGuard`] (the `spin_lock_irqsave` pattern, one register
//!   over: `sstatus.SIE` instead of x86 `IF`),
//! * [`add_user_task`] — the user-task creator, which builds the
//!   `sret` entry frame (the riscv analogue of the x86
//!   `prepare_ring3_stack` + `Ring3Frame`).
//!
//! Lock discipline mirrors x86: `context_switch` first,
//! `switch_to` second, drop the scheduler lock before the
//! register switch, and return early on a null `from` (see
//! `tasks::switch_to_task`). The syscall gate runs with
//! interrupts off (a trap clears `sstatus.SIE`), so the
//! pick-then-switch window in `scheduler_yield` cannot interleave
//! with a timer tick — the same guarantee the x86 interrupt gate
//! gives its yield path.
//!
//! Phase 8 (SMP): every scheduler access here goes through
//! `tasks::scheduler()` — the *current* hart's runqueue. All of
//! these paths run on the boot hart in practice (every userspace
//! task lives in the boot hart's scheduler), but the accessor
//! keeps them correct on any hart — a fault-kill or yield on a
//! secondary hart touches that hart's scheduler, never the boot
//! hart's. [`add_user_task`] is no exception (fix round 10): its
//! pid comes from `scheduler()` too — the boot hart need not be 0
//! for pids to stay unique (Defect 1), and `BOOT_HART` proved
//! unreliable on boot23 (it read 0 at load time), so no pid path
//! trusts it anymore.

use alloc::boxed::Box;
use alloc::string::String;
use core::sync::atomic::{AtomicU32, Ordering};

use rustos_hal::Cpu;
#[cfg(target_arch = "riscv64")]
use rustos_scheduler::context::prepare_initial_stack_riscv_raw;
use rustos_scheduler::{enter, switch, Context, Task, TaskId, TaskState};

/// Host stand-in for `prepare_initial_stack_riscv_raw` (fix round
/// 10): the real one is `cfg(any(test, target_arch =
/// "riscv64"))` in the scheduler crate, and a dependency is never
/// built with `cfg(test)` — so the kernel's host tests cannot see
/// it. This is the same layout, line for line (13 slots: `ra` =
/// entry, `s0`..`s11` = 0, top 16-aligned, `sp` = top − 104) —
/// see `rustos_scheduler::context::prepare_initial_stack_riscv_raw`.
/// The host twin never switches, so only the returned `sp` and the
/// written slots matter, and both match.
#[cfg(not(target_arch = "riscv64"))]
unsafe fn prepare_initial_stack_riscv_raw(
    stack: *mut u8,
    stack_size: usize,
    entry: u64,
) -> Option<u64> {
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
    unsafe {
        slots.add(0).write(entry);
        for i in 1..SLOTS {
            slots.add(i).write(0);
        }
    }
    Some(rsp as u64)
}

use super::frame::{RiscvTrapFrame, TRAP_FRAME_SIZE, USER_ENTRY_SSTATUS};
use super::tasks::{scheduler, TOTAL_TICKS};
use super::RiscvCpu;
use crate::riscv_println;

// The user-entry stub (see `src/riscv_entry.rs`): the first
// `switch()` to a user task `ret`s here, and the stub `sret`s
// into U-mode from the task's trap frame. Declared here, defined
// in the binary crate — the same pattern as `riscv_trap_entry`
// in `trap.rs` (the linker resolves it at the final link).
#[cfg(target_arch = "riscv64")]
unsafe extern "C" {
    fn riscv_user_entry();
}

/// Host stand-in for `riscv_user_entry` (fix round 10): the stub
/// is trap-entry asm in the binary crate, so it has no host
/// address. The host twin only drives the pid allocation, never
/// a real first switch — the address is recorded, never called.
#[cfg(not(target_arch = "riscv64"))]
fn host_user_entry_stub() {}

/// One user task's kernel stack, in bytes (16 KiB, like x86 and
/// like the kernel workers — the trap handler, the syscall
/// dispatcher, and a nested switch all run on it).
pub const USER_KERNEL_STACK_SIZE: usize = 16 * 1024;

/// Priority of userspace tasks (same as the kernel workers — the
/// Batch 8 lesson, one arch over: a user task at a lower priority
/// than the always-Ready workers would never run).
pub const USER_PRIORITY: u8 = 5;

/// Timer ticks since boot (10 ms each — the same `uptime` (1000)
/// contract as x86).
pub fn timer_ticks() -> u64 {
    TOTAL_TICKS.load(Ordering::Relaxed)
}

/// The currently-running task, if any (`None` before `init_tasks`).
pub fn current_task_id() -> Option<TaskId> {
    scheduler().lock().current_id()
}

/// True when the currently-running task is a U-mode (userspace)
/// task. The syscall dispatcher uses this to decide whether a
/// syscall buffer must be validated against the mapped user
/// regions (see `crate::syscall`): a userspace program that passes
/// a bad address gets `-EFAULT`, not a kernel fault. False before
/// `init_tasks` and for every kernel task.
pub fn current_task_is_user() -> bool {
    let sched = scheduler().lock();
    sched
        .current_id()
        .and_then(|id| sched.task(id))
        .map(|t| t.is_user)
        .unwrap_or(false)
}

/// Open-file table of the currently-running task (Batch 14's
/// shape, one arch over — no fs on riscv yet, so the table stays
/// empty, but the helpers exist so the shared dispatcher compiles
/// and the fd calls answer `-EBADF` instead of faulting). Each
/// helper locks the scheduler briefly and drops it before
/// returning. `None` / `false` when no task is running yet.
pub fn current_task_alloc_fd(entry: rustos_scheduler::OpenFile) -> Option<u64> {
    let mut sched = scheduler().lock();
    let id = sched.current_id()?;
    sched.task_mut(id)?.alloc_fd(entry)
}

/// The open-file entry for `fd` in the current task's table.
pub fn current_task_fd(fd: u64) -> Option<rustos_scheduler::OpenFile> {
    let sched = scheduler().lock();
    let id = sched.current_id()?;
    sched.task(id)?.fd_entry(fd)
}

/// Replace the entry for an open `fd` in the current task's table.
pub fn current_task_set_fd(fd: u64, entry: rustos_scheduler::OpenFile) -> bool {
    let mut sched = scheduler().lock();
    let Some(id) = sched.current_id() else {
        return false;
    };
    sched.task_mut(id).map(|t| t.set_fd(fd, entry)).unwrap_or(false)
}

/// Close `fd` in the current task's table, freeing its slot.
pub fn current_task_close_fd(fd: u64) -> bool {
    let mut sched = scheduler().lock();
    let Some(id) = sched.current_id() else {
        return false;
    };
    sched.task_mut(id).map(|t| t.close_fd(fd)).unwrap_or(false)
}

/// Voluntary yield (syscall `SYS_YIELD`): switch to the next Ready
/// task now, from syscall context. The syscall gate runs with
/// interrupts off (a trap clears `sstatus.SIE`), so the pick and
/// the switch cannot interleave with a timer tick. When nothing
/// else is Ready the caller stays on the current task with a fresh
/// quantum; with no tasks at all it is a no-op.
pub fn scheduler_yield() {
    let next = {
        let mut scheduler = scheduler().lock();
        let Some(current) = scheduler.current_id() else {
            return;
        };
        match scheduler.pick_next() {
            Some(next) => next,
            None => {
                if let Some(t) = scheduler.task_mut(current) {
                    t.reset_quantum();
                }
                return;
            }
        }
    };
    super::tasks::switch_to_task(next);
}

/// Park the current task on IPC (`msg_recv` on an empty mailbox)
/// and switch away. Mirrors the x86 `scheduler_block_ipc`:
/// `context_switch` first, `switch_to` second, flip the outgoing
/// task to `Blocked` after the bookkeeping, drop the lock, then
/// the register switch. Returns early (no block) when there is no
/// current task or nothing else Ready — blocking the sole task
/// would deadlock.
///
/// Phase 9: the `satp` reload for the incoming task happens
/// between the lock drop and the register switch, the same as in
/// `tasks::switch_to_task` (the incoming task's own root, or the
/// shared kernel root for a kernel task).
pub fn scheduler_block_ipc() {
    let (pair, satp_root) = {
        let mut scheduler = scheduler().lock();
        let Some(current) = scheduler.current_id() else {
            return;
        };
        let Some(next) = scheduler.pick_next() else {
            return;
        };
        let Some(pair) = (unsafe { scheduler.context_switch(next) }) else {
            return;
        };
        if pair.0.is_null() {
            return;
        }
        scheduler.switch_to(next);
        // Flip the outgoing task to Blocked AFTER the pointers are
        // taken and the switch bookkeeping is done.
        scheduler.block(current, crate::ipc::BLOCKED_ON_IPC);
        // Target only — the host `Context` has no `satp_root`
        // field and no host switch runs (see `switch_to_task` in
        // `tasks.rs`).
        #[cfg(target_arch = "riscv64")]
        let satp_root = unsafe { (*pair.1).satp_root };
        #[cfg(not(target_arch = "riscv64"))]
        let satp_root = 0u64;
        (pair, satp_root)
    };
    let (from, to) = pair;
    super::tasks::load_task_satp(satp_root);
    unsafe {
        switch(from, to);
    }
}

/// Wake a task blocked on IPC (`blocked_on` ==
/// [`crate::ipc::BLOCKED_ON_IPC`]): `Blocked` -> `Ready`. Called
/// after a successful `msg_send` to that pid
/// ([`crate::ipc::send`]). Only wakes IPC-blocked tasks. Returns
/// true when a task was woken.
pub fn ipc_wake(pid: u32) -> bool {
    let id = TaskId(pid as u64);
    let mut scheduler = scheduler().lock();
    let Some(t) = scheduler.task(id) else {
        return false;
    };
    if t.state != TaskState::Blocked || t.blocked_on != Some(crate::ipc::BLOCKED_ON_IPC) {
        return false;
    }
    scheduler.unblock(id)
}

/// Terminate the current task with `code` and switch to the next
/// Ready task. Never returns to the caller: the exiting task is
/// `Terminated` and its stack is abandoned — the switch uses
/// [`enter`] (load the next task's context, no save) instead of
/// [`switch`], because there is no context worth saving. The
/// exiting task's stack memory is not freed (no reaper yet); it
/// stays allocated until reboot.
///
/// Returns only when there is no Ready task to switch to (or no
/// task is current) — the caller must then halt, because the
/// current task is already dead. The fault-kill path funnels
/// through here too, so a faulted task's mailbox dies the same
/// way as an exited one's.
///
/// Phase 9: the `satp` reload for the incoming task happens
/// between the lock drop and the `enter()` — the exiting task's
/// table is abandoned with it, and the next task runs under its
/// own root (or the shared kernel root, for a kernel task).
pub fn exit_current_task(code: i32) {
    let (to, current, satp_root) = {
        let mut scheduler = scheduler().lock();
        let Some(current) = scheduler.current_id() else {
            return;
        };
        if !scheduler.exit(current, code) {
            return;
        }
        // The task's mailbox dies with it (Batch 12): any messages
        // still queued are dropped, and later sends to this pid
        // report -ESRCH.
        crate::ipc::drop(current.0 as u32);
        // The task's surfaces die with it (Desktop Phase 2): a
        // compositor that was killed mid-frame leaves no stale
        // surfaces behind, and a dead compositor's registration
        // clears so init can restart it and the new pid can take
        // over the display. Both run under the scheduler lock
        // (the same pattern as the mailbox drop above): the
        // surface lock is never nested under the scheduler lock
        // anywhere else, so there is no inversion, and the exit
        // path is the single funnel for exit + fault-kill.
        crate::surfaces::drop_owner_surfaces(current.0 as u32);
        super::gpu::release_if_compositor(current.0 as u32);
        let Some(next) = scheduler.pick_next() else {
            return;
        };
        let Some(task) = scheduler.task(next) else {
            return;
        };
        // Take the target's context pointer before switch_to(): the
        // bookkeeping does not reallocate the task list, so it stays
        // valid, and the lock is dropped before enter() below.
        let to = &task.context as *const Context;
        // Target only — the host `Context` has no `satp_root`
        // field and no host switch runs (see `switch_to_task` in
        // `tasks.rs`).
        #[cfg(target_arch = "riscv64")]
        let satp_root = task.context.satp_root;
        #[cfg(not(target_arch = "riscv64"))]
        let satp_root = 0u64;
        scheduler.switch_to(next);
        (to, current, satp_root)
    };
    notify_init_of_exit(current.0 as u32, code);
    super::tasks::load_task_satp(satp_root);
    unsafe {
        enter(to);
    }
}

/// Init's pid, once the kernel has loaded it (Phase 4). 0 means
/// "no init yet" — Phase 3 loads hello directly, with no init to
/// report to. Init is pid 2 on a real boot, when it exists.
static INIT_PID: AtomicU32 = AtomicU32::new(0);

/// Register init's pid (called once by the boot code, right after
/// loading init). Phase 3 never calls it — it exists so Phase 4
/// does not have to invent the machinery.
pub fn set_init_pid(pid: u32) {
    INIT_PID.store(pid, Ordering::SeqCst);
}

/// The registered init pid, or 0 when no init is registered.
pub fn init_pid() -> u32 {
    INIT_PID.load(Ordering::SeqCst)
}

/// The exit-notification message for a task that terminated with
/// `code`: `exit <pid> <code>` — the exact format init's
/// `parse_exit_notification` accepts. Pure, so host tests pin the
/// format without touching the statics.
pub fn exit_notification_message(pid: u32, code: i32) -> String {
    alloc::format!("exit {} {}", pid, code)
}

/// Tell init that a user task exited or was killed (Batch 13):
/// send `exit <pid> <code>` to init's mailbox. Skipped when no
/// init is registered, and when the exiting task IS init.
/// Send errors are ignored: init's mailbox may already be gone.
/// Locking: the send takes MAILBOXES, then the scheduler for the
/// wake — so this must never run under the scheduler lock. The
/// only caller, [`exit_current_task`], calls it after dropping
/// that lock and before `enter(to)`.
pub fn notify_init_of_exit(pid: u32, code: i32) {
    let init = INIT_PID.load(Ordering::SeqCst);
    if init == 0 || init == pid {
        return;
    }
    let msg = exit_notification_message(pid, code);
    let _ = crate::ipc::send(init, msg.as_bytes());
}

/// Guard that disables interrupts for a critical section and
/// restores the previous SIE state on drop — the `spin_lock_irqsave`
/// pattern, one register over. Interrupts are only re-enabled if
/// they were enabled when the guard was created, so nested guards
/// and use from trap context (where SIE is already off) are both
/// safe: the inner drop restores SIE to off, the outer drop
/// restores it to on.
///
/// Why this exists (Batch 8 wedge, one arch over): a `spin::Mutex`
/// taken by preemptible S-mode code and by non-preemptible code is
/// a deadlock. The console's print lock (`console::print`) is
/// taken under this same discipline — interrupts disabled while
/// held, so a timer handler can never want it while preemptible
/// code holds it — and the scheduler lock is the same hazard:
/// the timer handler takes it, so any preemptible path that takes
/// it must hold an `IrqGuard` first (or run with interrupts
/// already off, as the boot and trap paths do).
pub struct IrqGuard {
    was_enabled: bool,
}

impl IrqGuard {
    /// Disable interrupts, remembering whether they were on.
    pub fn hold() -> Self {
        let was_enabled = RiscvCpu::interrupts_enabled();
        RiscvCpu::disable_interrupts();
        Self { was_enabled }
    }
}

impl Drop for IrqGuard {
    fn drop(&mut self) {
        if self.was_enabled {
            RiscvCpu::enable_interrupts();
        }
    }
}

/// A user task's buffer: the trap frame at the bottom (lowest
/// address), the usable kernel stack above it. 16-byte aligned —
/// the frame and the stack top both land 16-aligned (304 is
/// divisible by 16, so the usable stack starts aligned too). The
/// same shape as the kernel workers' buffers in `tasks.rs`.
#[repr(align(16))]
struct AlignedBuf([u8; USER_KERNEL_STACK_SIZE + TRAP_FRAME_SIZE]);

/// Create a U-mode task for a loaded program and register it with
/// the scheduler. `loaded` is the loader's result (entry, initial
/// user `sp`, heap, per-task page-table root, mapped regions).
/// Returns the new task's pid.
///
/// The first `switch()` to this task `ret`s into
/// `riscv_user_entry` (the stub's address is the task's `ra`, in
/// both the `Context` and the prepared kernel stack), and the stub
/// `sret`s into U-mode from the trap frame — which is pre-filled
/// here: `sepc` = entry, `regs[2]` (sp) = `user_rsp`, `sstatus` =
/// [`USER_ENTRY_SSTATUS`] (SPP=U, SPIE=1, SUM=1), `kernel_sp` =
/// the kernel stack top (the trap entry switches `sp` to it on a
/// U-mode trap, so the handler never runs on a user stack).
/// `gp`/`tp` stay 0: the programs use no gp-relative addressing
/// (verified on the hello ELF — no `R_RISCV_GPREL` relocations,
/// no `gp` use in the disassembly) and no thread pointer.
///
/// Phase 9: the task's `Context.satp_root` is the loader's
/// per-task root, so the first switch to it (and every later one)
/// loads that table — the task runs under its own mappings, and
/// no other task's pages are reachable from it. The mapped
/// regions are registered under the new pid, so the dispatcher's
/// buffer checks are scoped to this task (see `userspace`).
///
/// The task's mailbox is created here, so a send to its pid works
/// from the moment the task exists.
///
/// # Safety (callers)
///
/// Callers must run with interrupts off (the boot load and the
/// syscall gate both do): the pid is computed from the current
/// hart's scheduler's task list (see `next_task_id`) in the same
/// lock scope as the `add_existing` below, and a timer tick
/// between that read and the insert could hand out the same pid
/// twice. The uniqueness bump inside that scope is the second
/// line of defence if the contract is ever broken.
pub fn add_user_task(
    name: &'static str,
    priority: u8,
    loaded: &super::userspace::LoadedUserProgram,
) -> TaskId {
    let entry = loaded.entry;
    let user_rsp = loaded.user_rsp;
    #[cfg(target_arch = "riscv64")]
    let stub = riscv_user_entry as *const () as u64;
    // Host: no user-entry stub exists (it is trap-entry asm in the
    // binary crate); the address is never dereferenced by the host
    // twin, which only drives the pid allocation below.
    #[cfg(not(target_arch = "riscv64"))]
    let stub = host_user_entry_stub as *const () as u64;
    // Fix round 2 (Symptom A, same bug class as `create_worker`):
    // `Box::new(AlignedBuf([0u8; N]))` materialized the 16.7 KiB
    // array on the stack in debug builds. The boot hart runs this
    // on its 64 KiB boot stack with a deeper call chain behind it,
    // so the same overflow could bite here — `new_zeroed`
    // allocates the zeroed buffer directly on the heap instead.
    // (`new_zeroed` initializes every byte, so `assume_init` is
    // sound; the `unsafe` is the API's requirement, not a risk.)
    let buf = Box::leak(unsafe { Box::<AlignedBuf>::new_zeroed().assume_init() });
    let base = buf.0.as_mut_ptr();
    let frame_ptr = base as usize;
    let stack_ptr = unsafe { base.add(TRAP_FRAME_SIZE) };
    let sp = unsafe { prepare_initial_stack_riscv_raw(stack_ptr, USER_KERNEL_STACK_SIZE, stub) }
        .expect("user kernel stack too small");
    let top = frame_ptr as u64 + (USER_KERNEL_STACK_SIZE + TRAP_FRAME_SIZE) as u64;
    // Pre-fill the trap frame for the first `sret` (see the doc
    // comment above). The frame starts zeroed (the buffer is
    // zero-filled), so `gp`/`tp`/the rest stay 0.
    let frame = unsafe { &mut *(frame_ptr as *mut RiscvTrapFrame) };
    frame.sepc = entry as usize;
    frame.regs[2] = user_rsp as usize;
    frame.sstatus = USER_ENTRY_SSTATUS;
    frame.kernel_sp = top as usize;
    // Record the hart in the frame: the trap entry loads `tp`
    // from it on every trap, so a syscall from this task runs its
    // handler with `tp` = the hart id, not whatever scratch value
    // the program left in `tp` (the compositor bug — without
    // this, `current_pid()` read the wrong scheduler and
    // returned 0, so `fb_takeover` failed with -EINVAL).
    // Userspace always runs on the boot hart, and the hart is
    // read from `tp` (`current_hart()`), not from `BOOT_HART`
    // (fix round 10: boot23's `BOOT_HART` read stale, which
    // would have stamped 0 into every user frame and sent every
    // syscall's handler to the wrong scheduler).
    frame.hart_id = super::tasks::current_hart();
    // Fix round 10 (the boot23 pid collision): the pid comes from
    // the CURRENT hart's scheduler — `scheduler()`, tp-derived —
    // in the same lock scope as the `add_existing` below, never
    // from `scheduler_for(boot_hart())`. The load always runs on
    // the boot hart with interrupts off, and `tp` is reliable
    // there post-tp-fix (the trap entry installs it from the
    // frame; `switch()` never touches it) — so this hart's
    // scheduler is the one holding its kernel tasks (idle 0,
    // worker-a 1, worker-b 2), whatever `BOOT_HART` says. Boot23
    // proved `BOOT_HART` cannot be trusted here: it read 0 at
    // load time (boot hart 3), so the old code allocated init's
    // pid from the EMPTY slot 0 (pid 1, colliding with worker-a
    // once hart 0's secondary created it there) and shifted every
    // later userspace pid down by 2. The uniqueness bump below is
    // the second line of defence: a pid already present in the
    // target scheduler is never handed out twice, even if the
    // scheduler already holds a duplicate (as slot 0 did on
    // boot23) or the caller broke the interrupts-off contract
    // between allocation and insert.
    let id = {
        let mut scheduler = super::tasks::scheduler().lock();
        let mut id = scheduler.next_task_id();
        while scheduler.task(id).is_some() {
            id = TaskId(id.0 + 1);
        }
        let task =
            Task::new_for_user(id, name, priority, sp, top, USER_KERNEL_STACK_SIZE, stub);
        // The `switch()` asm reads these two fields from the
        // incoming context (`sscratch` ← `trap_frame`, `satp` ←
        // `satp_root`). The riscv `Context` that carries them is
        // `cfg(target_arch = "riscv64")` — the host `Context` has
        // no such fields, and no host switch ever runs — so the
        // writes are target-only. The frame itself is still
        // pre-filled above (and its pointer is recoverable from
        // `stack_top` on the host); the pid logic is unaffected.
        #[cfg(target_arch = "riscv64")]
        let task = {
            let mut task = task;
            task.context.trap_frame = frame_ptr as u64;
            // Phase 9: this task's own page-table root (0 would mean the
            // shared kernel root — only kernel tasks get that).
            task.context.satp_root = loaded.satp_root as u64;
            task
        };
        scheduler.add_existing(task);
        id
    };
    super::userspace::register_user_regions(id.0, &loaded.regions);
    crate::ipc::create(id.0 as u32);
    riscv_println!(
        "task: pid {} name={} state=Ready stack {:#x}-{:#x} (user, entry {:#x}, satp root {:#x})",
        id.0,
        name,
        top - USER_KERNEL_STACK_SIZE as u64,
        top,
        entry,
        loaded.satp_root
    );
    id
}

/// True when any non-terminated userspace task exists.
pub fn has_live_user_task() -> bool {
    scheduler().lock().has_live_user_task()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::riscv64::tasks as tasks;
    use crate::arch::riscv64::userspace::LoadedUserProgram;

    /// A fake loaded userspace program: entry + stack only — the
    /// pid path never executes it, so the addresses are arbitrary.
    fn fake_loaded() -> LoadedUserProgram {
        LoadedUserProgram {
            entry: 0x400000,
            user_rsp: 0x800000,
            heap_base: 0,
            heap_size: 0,
            segments: 1,
            satp_root: 0,
            regions: alloc::vec![],
        }
    }

    fn idle_entry_for_test() {}

    #[test]
    fn user_pids_survive_a_stale_boot_hart() {
        // Fix round 10 (boot23 pid collision): `init_tasks(3)`
        // ran, so the kernel tasks live in slot 3 — but
        // `BOOT_HART` read 0 at load time, so the old
        // `add_user_task` allocated init's pid from the EMPTY slot
        // 0 (pid 1, colliding with worker-a once hart 0's
        // secondary created it there) and shifted every later
        // userspace pid down by 2 (sh 3, hello 4, compositor 5,
        // terminal 6 instead of 4, 5, 6, 7). The pid now comes
        // from the CURRENT hart's scheduler (`scheduler()`,
        // tp-derived), which holds this hart's kernel tasks
        // regardless of what `BOOT_HART` says — plus a uniqueness
        // bump, so a pid already present in that scheduler is
        // never handed out twice.
        //
        // The stale read is forced explicitly: `BOOT_HART` is a
        // process-wide static shared with the other host tests,
        // so the test sets the boot23 condition itself instead of
        // assuming no other test recorded a boot hart first.
        super::RiscvCpu::set_hart_id(3);
        tasks::init_tasks(3);
        tasks::set_boot_hart_for_test(0);

        let init = add_user_task("init", 5, &fake_loaded());
        assert_eq!(init, TaskId(3));
        // The frame records the CURRENT hart (3), not the stale
        // boot hart (0): a syscall trap from this task loads
        // tp=3, so the handler reads the right scheduler. The
        // frame pointer is not in the host `Context` (no
        // `trap_frame` field there — see the note in
        // `add_user_task`), but it is recoverable from the task's
        // stack top: the buffer is the trap frame followed by the
        // kernel stack, and `stack_top` is one past the end.
        let stack_top = tasks::scheduler()
            .lock()
            .task(init)
            .expect("init task present")
            .stack_top;
        let frame_ptr =
            (stack_top - (USER_KERNEL_STACK_SIZE + TRAP_FRAME_SIZE) as u64) as *const RiscvTrapFrame;
        let hart_id = unsafe { (*frame_ptr).hart_id };
        assert_eq!(hart_id, 3);

        // The next userspace pids follow in order: sh 4, hello 5.
        assert_eq!(add_user_task("sh", 5, &fake_loaded()), TaskId(4));
        assert_eq!(add_user_task("hello", 5, &fake_loaded()), TaskId(5));

        // Uniqueness bump: plant a task with the next id (6) in
        // the scheduler first, and the allocator skips it instead
        // of handing out a duplicate.
        {
            let mut sched = tasks::scheduler().lock();
            let buf = alloc::boxed::Box::leak(alloc::boxed::Box::new([0u8; 8192]));
            let rsp = unsafe { Task::prepare_stack(buf.as_mut_ptr(), buf.len(), idle_entry_for_test) }
                .expect("stack");
            let top = buf.as_ptr() as u64 + buf.len() as u64;
            sched.add_existing(Task::new(
                TaskId(6),
                "planted",
                5,
                rsp,
                top,
                buf.len(),
                idle_entry_for_test,
            ));
        }
        assert_eq!(add_user_task("compositor", 5, &fake_loaded()), TaskId(7));
    }
}
