//! The riscv64 kernel tasks (Phase 2 of the RISC-V port): idle +
//! two workers on the shared [`Scheduler`].
//!
//! Three tasks per hart, all priority 5 — the Batch 8 lesson, one
//! arch over: idle at the same priority as the always-Ready
//! workers, or round-robin never visits it. Idle is the boot
//! context itself (TaskId(0), an empty `Context` whose `sp` the
//! first preemption fills in, `trap_frame` = the hart's static
//! boot frame); the workers get 16 KiB heap stacks each, with
//! their trap frame at the bottom of the same buffer (304 bytes
//! reserved, the struct is 304).
//!
//! The task stacks come from the kernel heap (`Box::leak`ed, never
//! freed — no reaper yet, like the x86 worker stack). The first
//! entry is the boot code enabling interrupts and becoming the idle
//! loop (`wfi` + an uptime print every 1000 ticks — 10 s, first
//! at 100 ticks); the first timer tick preempts idle to a worker.
//!
//! Lock discipline mirrors x86 (`arch/x86_64/interrupts.rs`):
//! `switch_to_task` does `context_switch` first, `switch_to`
//! second, drops the scheduler lock before the register switch,
//! and returns early on a null `from`.
//!
//! Phase 8 (SMP): one scheduler per hart. The shared
//! [`Scheduler`] has a single `current` field, so one scheduler
//! cannot represent two harts running two different tasks —
//! [`HART_SCHEDULERS`] holds one `Mutex<Scheduler>` per hart, and
//! [`scheduler()`] returns the *current* hart's (from `tp`, see
//! `RiscvCpu::hart_id`). A task never migrates: the boot hart's
//! scheduler holds idle + workers + all userspace, each secondary
//! hart's holds its own idle + workers. The timer handler, the
//! yield path, and the syscall paths all go through
//! [`scheduler()`], so each hart only ever locks its own
//! runqueue — the only locks shared across harts are the heap,
//! the console print lock, and the mailboxes (boot-hart-only in
//! practice), each audited in its own module.
//
//! The boot hart is whichever hart OpenSBI booted — not
//! necessarily 0 (a QEMU run chose hart 1). `init_tasks` records
//! it in `BOOT_HART` (see `boot_hart()`); the pid source for
//! userspace tasks reads the boot hart's scheduler explicitly,
//! never `scheduler()` alone, so a non-zero boot hart can never
//! hand out a pid that collides with a kernel task (Defect 1).

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use alloc::boxed::Box;
use lazy_static::lazy_static;
use rustos_hal::Cpu;
use rustos_scheduler::{switch, Scheduler, Task, TaskId};
use spin::Mutex;

use super::cadence::should_periodic_print;
use super::frame::{KERNEL_ENTRY_SSTATUS, RiscvTrapFrame, TRAP_FRAME_SIZE};
use super::smp::MAX_HARTS;
use super::trap::hart_trap_frame;
use super::RiscvCpu;
use crate::riscv_println;

/// The hart OpenSBI booted (the hart that runs
/// `riscv_kernel_main`). Recorded once by `init_tasks` from the
/// `a0` register, before anything reads it. This is NOT
/// necessarily 0: QEMU's `-smp 4` run chose hart 1, and every
/// hardcoded "boot hart is 0" in this file was a defect (Defect 1:
/// the boot hart's tasks went into slot 0 while `scheduler()`
/// resolved by the real hart id, so `add_user_task` read an empty
/// scheduler and gave init pid 1 — the same as worker-a).
/// `current_hart()` (from `tp`) is still the right accessor for
/// "which hart am I running on"; `boot_hart()` is for "which
/// scheduler holds the boot hart's tasks".
static BOOT_HART: AtomicUsize = AtomicUsize::new(0);

/// Record the boot hart id. Called once, by the boot hart, from
/// `init_tasks` — before any scheduler, trap frame, or userspace
/// load reads it.
pub fn set_boot_hart(hart: usize) {
    BOOT_HART.store(hart.min(MAX_HARTS - 1), Ordering::Release);
}

/// The hart OpenSBI booted. Valid once `init_tasks` has run
/// (it runs before any read).
pub fn boot_hart() -> usize {
    BOOT_HART.load(Ordering::Acquire)
}

/// Test-only: overwrite the recorded boot hart (fix round 10).
/// The host regression tests use it to simulate the stale
/// `BOOT_HART` the boot23 kernel showed — `init_tasks(3)` ran,
/// but the value read back at load time was 0 — and prove the pid
/// allocation and the external-interrupt claim hold anyway.
/// Never called on the target.
#[cfg(test)]
pub fn set_boot_hart_for_test(hart: usize) {
    BOOT_HART.store(hart, Ordering::Release);
}

// One scheduler per hart (Phase 8 — see the module docs). `Scheduler::new`
// is not `const`, so the array is built once, lazily, with
// `core::array::from_fn` — the first access (the boot hart's
// `init_tasks`) builds all eight; a secondary hart's first access
// finds its own already built. Index `boot_hart()` is the boot
// hart's scheduler — the one Phases 2–7 called `SCHEDULER` — and
// every userspace task lives there. (Defect 1: this used to say
// index 0, which was wrong whenever OpenSBI booted another hart.)
lazy_static! {
    pub static ref HART_SCHEDULERS: [Mutex<Scheduler>; MAX_HARTS] =
        core::array::from_fn(|_| Mutex::new(Scheduler::new()));
}

/// The current hart, clamped to the scheduler table: `tp` reads
/// the real hart id (see `RiscvCpu::hart_id`), and a hart at or
/// above `MAX_HARTS` can never reach here — `_start` parks it —
/// so the clamp is defensive, not a path any boot takes.
pub fn current_hart() -> usize {
    RiscvCpu::hart_id().min(MAX_HARTS - 1)
}

/// The current hart's scheduler — the runqueue the timer handler,
/// the yield path, and the syscall paths lock. Each hart only ever
/// locks its own (Phase 8).
pub fn scheduler() -> &'static Mutex<Scheduler> {
    &HART_SCHEDULERS[current_hart()]
}

/// One hart's scheduler, by number (the boot hart creating a
/// secondary's tasks before starting it uses this; anything
/// running on a hart uses [`scheduler()`] instead).
pub fn scheduler_for(hart: usize) -> &'static Mutex<Scheduler> {
    &HART_SCHEDULERS[hart.min(MAX_HARTS - 1)]
}

/// Timer ticks since boot (10 ms each — the same `uptime` (1000)
/// contract as x86). Mirrored into the scheduler's own tick count
/// by the timer handler, for the boot lines.
pub static TOTAL_TICKS: AtomicU64 = AtomicU64::new(0);

/// One worker stack, in bytes (16 KiB, like x86).
pub const WORKER_STACK_SIZE: usize = 16 * 1024;

/// All kernel tasks run at the same priority (see the module docs).
const KERNEL_PRIORITY: u8 = 5;

/// A worker's buffer: the trap frame at the bottom (lowest
/// address), the usable stack above it. 16-byte aligned — the
/// frame and the stack top both land 16-aligned (304 is divisible
/// by 16, so the usable stack starts aligned too).
#[repr(align(16))]
struct AlignedBuf([u8; WORKER_STACK_SIZE + TRAP_FRAME_SIZE]);

/// Create the three kernel tasks for `hart`, with interrupts off
/// (the timer IRQ takes the same scheduler lock — a tick landing
/// mid-creation would see a half-built task list). Prints the task
/// list. Returns nothing: the scheduler is the global
/// [`HART_SCHEDULERS`].
///
/// The caller holds the invariant: `init_tasks` (the boot hart)
/// runs from the boot code with interrupts off; `init_secondary_tasks`
/// runs from the secondary's own entry, also with interrupts off
/// on that hart. The tasks are created in the *caller's* hart
/// scheduler when the caller is the boot hart creating the boot
/// hart's, and in the secondary's own scheduler when the secondary
/// creates its own — never in another hart's scheduler while that
/// hart is running.
pub fn init_tasks(hart: usize) {
    set_boot_hart(hart);
    init_hart_tasks(hart);
}

/// Create the three kernel tasks for a secondary hart, in that
/// hart's own scheduler. Called by the secondary itself (see
/// `smp::riscv_secondary_main`), with interrupts off on that
/// hart — the boot hart never touches a secondary's scheduler
/// after starting it.
pub fn init_secondary_tasks(hart: usize) {
    init_hart_tasks(hart);
}

fn init_hart_tasks(hart: usize) {
    // Interrupts are already off on this hart (the boot code
    // disabled them first / the secondary entry disabled them);
    // this is a belt-and-braces re-assertion of the invariant,
    // not a toggle — `init_hart_tasks` must never run with a live
    // timer on this hart.
    RiscvCpu::disable_interrupts();

    let snapshot = {
        let mut scheduler = scheduler_for(hart).lock();
        // Idle: the kernel's own boot context on this hart. Its
        // Context starts empty — `switch()` fills in `sp` the
        // first time the timer preempts it, and that saved `sp` is
        // what resumes it. The entry is never called (see
        // `idle_entry`); the record exists so the scheduler can
        // switch back to it. TaskId(0) is the kernel's pid on this
        // hart; `current` is `Option<TaskId>`, so `Some(0)` is
        // unambiguous against "no task". Its trap frame is this
        // hart's static boot frame — the `sscratch` value the
        // hart's entry code installed. Task ids are per-scheduler
        // in Phase 8 (see the module docs): hart 1's idle is
        // TaskId(0) in hart 1's scheduler, the same number as hart
        // 0's — the schedulers never compare ids across harts.
        let idle = Task::new(TaskId(0), "idle", KERNEL_PRIORITY, 0, 0, 0, idle_entry);
        // The `switch()` asm reads `trap_frame` from the incoming
        // context to set `sscratch`. The riscv `Context` that
        // carries it is `cfg(target_arch = "riscv64")` — the host
        // `Context` has no such field, and no host switch ever
        // runs — so the write is target-only.
        #[cfg(target_arch = "riscv64")]
        let idle = {
            let mut idle = idle;
            idle.context.trap_frame = hart_trap_frame(hart) as usize as u64;
            idle
        };
        // Fix round 3 (defence-in-depth): pre-fill the boot
        // frame's `sstatus` so a virgin kernel frame reads
        // SPIE|SPP(S)|SUM, not 0. Fixes nothing alone — the riscv
        // `switch()`/`enter()` asm re-enabling SIE is the real
        // fix — see `KERNEL_ENTRY_SSTATUS`.
        unsafe { (*hart_trap_frame(hart)).sstatus = KERNEL_ENTRY_SSTATUS };
        scheduler.add_existing(idle);

        // Two workers, each with its own heap buffer.
        create_worker(&mut scheduler, hart, TaskId(1), "worker-a", worker_a_entry);
        create_worker(&mut scheduler, hart, TaskId(2), "worker-b", worker_b_entry);

        // The kernel itself is the current task from here on.
        scheduler.switch_to(TaskId(0));
        scheduler
            .tasks()
            .iter()
            .map(|t| (t.id, t.name, t.state, t.stack_bottom(), t.stack_top))
            .collect::<alloc::vec::Vec<_>>()
    };

    // Prints happen with interrupts still off on this hart: the
    // first switch must not preempt idle before the task list has
    // landed in the log.
    riscv_println!("tasks: hart {} {} created", hart, snapshot.len());
    for (id, name, state, bottom, top) in snapshot {
        if id.0 == 0 {
            riscv_println!(
                "task: hart {} pid {} name={} state={:?} stack boot (untracked)",
                hart, id.0, name, state
            );
        } else {
            riscv_println!(
                "task: hart {} pid {} name={} state={:?} stack {:#x}-{:#x}",
                hart, id.0, name, state, bottom, top
            );
        }
    }
}

/// Create one worker task: leak a heap buffer, put its trap frame
/// at the bottom, prepare the usable stack above it so the first
/// `switch()` to it `ret`s into `entry`, and add it to the
/// scheduler. The frame pointer goes into the task's `Context`
/// (`switch()` loads `sscratch` from it).
fn create_worker(
    scheduler: &mut Scheduler,
    hart: usize,
    id: TaskId,
    name: &'static str,
    entry: fn(),
) {
    // Fix round 2 (Symptom A — the on-box hart-1 fault): the old
    // `Box::new(AlignedBuf([0u8; N]))` materialized the 16.7 KiB
    // array on the stack TWICE in debug builds — `create_worker`'s
    // frame was 34,432 bytes, larger than the whole 32 KiB
    // secondary stack. Hart 0's overflow wrote zeros across hart
    // 1's live stack (the zero-fill staging memcpy covered hart
    // 1's idle `Task::new` spill slot), so its return-slot pointer
    // read back as 0 and the next store faulted at address 0x1b0.
    // `new_zeroed` allocates the zeroed buffer directly on the
    // heap — nothing large ever lives on the stack here anymore.
    // (`new_zeroed` initializes every byte, so `assume_init` is
    // sound; the `unsafe` is the API's requirement, not a risk.)
    let buf = Box::leak(unsafe { Box::<AlignedBuf>::new_zeroed().assume_init() });
    let base = buf.0.as_mut_ptr();
    // The trap frame lives at the bottom of the buffer (the lowest
    // 304 bytes); the usable stack is the 16 KiB above it.
    let frame_ptr = base as usize;
    let stack_ptr = unsafe { base.add(TRAP_FRAME_SIZE) };
    let sp = unsafe { Task::prepare_stack(stack_ptr, WORKER_STACK_SIZE, entry) }
        .expect("worker stack too small");
    let top = frame_ptr as u64 + (WORKER_STACK_SIZE + TRAP_FRAME_SIZE) as u64;
    let task = Task::new(id, name, KERNEL_PRIORITY, sp, top, WORKER_STACK_SIZE, entry);
    // Target-only: see the `trap_frame` note in `init_hart_tasks`.
    #[cfg(target_arch = "riscv64")]
    let task = {
        let mut task = task;
        task.context.trap_frame = frame_ptr as u64;
        task
    };
    // Fix round 3 (defence-in-depth): pre-fill the worker frame's
    // `sstatus` so a virgin kernel frame reads SPIE|SPP(S)|SUM,
    // not 0 — see `KERNEL_ENTRY_SSTATUS`. Fixes nothing alone.
    // And record the hart in the frame: the trap entry loads `tp`
    // from it on every trap, so the kernel side of a trap always
    // runs with `tp` = this hart's id even when userspace has
    // clobbered `tp` (workers never run userspace, but their
    // frames take timer traps — the same discipline, one place).
    unsafe {
        (*(frame_ptr as *mut RiscvTrapFrame)).sstatus = KERNEL_ENTRY_SSTATUS;
        (*(frame_ptr as *mut RiscvTrapFrame)).hart_id = hart.min(MAX_HARTS - 1);
    }
    scheduler.add_existing(task);
}

/// Switch the CPU to `next`. Mirrors x86 `switch_to_task`:
/// `context_switch` first (the `from`/`to` pointers),
/// `switch_to` second (the bookkeeping), drop the lock, then the
/// register switch. Returns early on a null `from` (no current
/// task to save — a null `from` would store `sp` at address 0).
/// The switch stays on this hart: `next` is a task in the
/// *current* hart's scheduler (Phase 8 — tasks never migrate).
///
/// Phase 9: the `satp` reload happens here, before the register
/// switch — the incoming task's own root for a user task, the
/// shared kernel root for a kernel task (see [`load_task_satp`]).
/// The write goes first because both kernel stacks and all kernel
/// code are mapped in either table (the kernel megapages are
/// copied into every user root, supervisor-only), so the switch
/// itself runs identically under the old or the new root.
pub fn switch_to_task(next: TaskId) {
    let (pair, satp_root) = {
        let mut scheduler = scheduler().lock();
        let Some(pair) = (unsafe { scheduler.context_switch(next) }) else {
            return;
        };
        if pair.0.is_null() {
            return;
        }
        scheduler.switch_to(next);
        // Read the incoming task's table root while the lock is
        // held: the context pointer stays valid, but the value
        // belongs with the bookkeeping above, not with the
        // register switch below. Target only — the host `Context`
        // has no `satp_root` field and no host switch runs
        // (`load_task_satp` is a host no-op anyway).
        #[cfg(target_arch = "riscv64")]
        let satp_root = unsafe { (*pair.1).satp_root };
        #[cfg(not(target_arch = "riscv64"))]
        let satp_root = 0u64;
        (pair, satp_root)
    };
    let (from, to) = pair;
    load_task_satp(satp_root);
    unsafe {
        switch(from, to);
    }
}

/// The `satp` root for a task whose context carries `task_root`:
/// the task's own per-task root when it has one, else the shared
/// kernel root. 0 when neither is known yet (before the MMU is
/// live — and no switch runs then either).
#[cfg(target_arch = "riscv64")]
pub fn satp_root_for(task_root: u64) -> usize {
    if task_root != 0 {
        task_root as usize
    } else {
        super::smp::satp_root()
    }
}

/// Host: no `satp` root is ever shared (the secondary-start
/// handshake does not exist on the host); the selection itself is
/// the same, minus the shared-root read.
#[cfg(not(target_arch = "riscv64"))]
pub fn satp_root_for(task_root: u64) -> usize {
    if task_root != 0 {
        task_root as usize
    } else {
        0
    }
}

/// Load the `satp` for the task whose context root is
/// `task_root` (0 = a kernel task: the shared kernel root).
/// No-op before the MMU is live (no root known yet). Each hart
/// writes ITS OWN `satp` CSR (Phase 8): the value is resolved
/// from the task being switched to on this hart, so one hart's
/// table can never leak into another's — a secondary hart's
/// kernel tasks all resolve to the shared kernel root, and a
/// secondary never switches to a user task at all.
#[cfg(target_arch = "riscv64")]
pub fn load_task_satp(task_root: u64) {
    let root = satp_root_for(task_root);
    if root != 0 {
        super::mmu::load_satp(root);
    }
}

/// Host: no `satp` register to load.
#[cfg(not(target_arch = "riscv64"))]
pub fn load_task_satp(_task_root: u64) {}

/// The idle task's entry: never called (see `init_tasks` — the
/// boot context resumes through its saved `sp`, not through this
/// function). It exists so `Task::new` has an entry to record.
fn idle_entry() {
    loop {
        // Host: no `wfi` instruction; never called on the host
        // anyway (the idle task is never switched to there).
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("wfi");
        }
        #[cfg(not(target_arch = "riscv64"))]
        core::hint::spin_loop();
    }
}

/// The boot code's loop after interrupts are on: wait for the next
/// interrupt, and print uptime every 1000 ticks (10 s at 100 Hz),
/// first at 100 ticks (1 s) — fix round 5: the 5 s cadence still
/// scrolled the shell prompt away on `-smp 4`.
/// The first timer tick preempts this loop to a worker; the
/// scheduler brings it back when the workers' quanta run out.
pub fn idle_loop() -> ! {
    idle_loop_for(current_hart());
}

/// A secondary hart's idle loop (Phase 8): the same wait +
/// uptime print, without the GPU stats — the display is hart 0's
/// console mirror, and the secondary's uptime line still reaches
/// it through the serial print. The uptime line is tagged with
/// the hart, so on `-smp 4` the uptime lines come from all four
/// harts.
pub fn secondary_idle_loop(hart: usize) -> ! {
    let mut last_printed = 0u64;
    loop {
        unsafe {
            core::arch::asm!("wfi");
        }
        let ticks = TOTAL_TICKS.load(Ordering::Relaxed);
        if should_periodic_print(ticks, last_printed) {
            last_printed = ticks;
            riscv_println!(
                "riscv: hart {} uptime {} ticks ({} ms)",
                hart,
                ticks,
                ticks * 10
            );
        }
    }
}

fn idle_loop_for(hart: usize) -> ! {
    let mut last_printed = 0u64;
    loop {
        unsafe {
            core::arch::asm!("wfi");
        }
        let ticks = TOTAL_TICKS.load(Ordering::Relaxed);
        if should_periodic_print(ticks, last_printed) {
            last_printed = ticks;
            riscv_println!(
                "riscv: hart {} uptime {} ticks ({} ms)",
                hart,
                ticks,
                ticks * 10
            );
            // Framebuffer proof (Phase 6): the display's glyph
            // count, lit pixels, and checksum alongside the
            // uptime — a changing, non-zero checksum proves the
            // console is really rendering, not just allocated.
            // Absent when the GPU never came up (serial-only
            // boot) or when the mirror lock is busy that tick.
            if let Some(s) = super::gpu::stats() {
                riscv_println!(
                    "gpu: {}x{} {} cols x {} rows, glyphs {}, lit {}, checksum {:#x}",
                    s.width, s.height, s.cols, s.rows, s.glyphs_drawn, s.lit_pixels, s.checksum
                );
            }
        }
    }
}

/// Worker A: loop, printing at most once every 10 s so the
/// tick-driven switching is visible on the serial log without
/// burying it — fix round 5: the old once-per-second cap was
/// still 8 lines a second on `-smp 4` (two workers x four
/// harts), and the shell prompt scrolled away before anyone
/// could read it. The first print is at 100 ticks (1 s), the
/// proof of life at boot; after that, every 1000 ticks. The
/// cadence is tick-based and each worker keeps its own
/// last-printed tick. The line is tagged with the hart it ran
/// on (Phase 8): on `-smp 4` the A/B lines come from every hart
/// with workers, which is the visible proof that work is
/// scheduled across harts, not just on hart 0.
fn worker_a_entry() {
    let mut i = 0u64;
    let mut last_printed = 0u64;
    loop {
        i += 1;
        let ticks = TOTAL_TICKS.load(Ordering::Relaxed);
        if should_periodic_print(ticks, last_printed) {
            last_printed = ticks;
            riscv_println!(
                "sched: hart {} worker A iter {} (ticks {})",
                RiscvCpu::hart_id(),
                i,
                ticks
            );
        }
    }
}

/// Worker B: as A, so the two lines alternate on the log —
/// same once-every-10-s tick-based cadence.
fn worker_b_entry() {
    let mut i = 0u64;
    let mut last_printed = 0u64;
    loop {
        i += 1;
        let ticks = TOTAL_TICKS.load(Ordering::Relaxed);
        if should_periodic_print(ticks, last_printed) {
            last_printed = ticks;
            riscv_println!(
                "sched: hart {} worker B iter {} (ticks {})",
                RiscvCpu::hart_id(),
                i,
                ticks
            );
        }
    }
}
