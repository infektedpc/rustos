# RustOS round log — RISC-V guest-bug fixes (Round 9 / bug-agent work)

## Bug 1 — compositor exits code 1 (FIXED, boot-verified)

Two root causes, both fixed; the compositor now stays alive.

### 1a. Trap entry never installed the hart id (`tp`) — kernel fix

- Diagnosis: `current_hart()` reads `tp` for the hart id, but the
  trap entry saved/restored the *user's* `tp` and never installed
  the hart id. rustc uses `tp` as a scratch register in userspace
  (151 tp-writing instructions in the compositor binary), so
  `current_pid()` read the wrong scheduler, returned 0, and
  `gpu::take_over(0)` failed with `-EINVAL`. Confirmed on QEMU by
  the on-box run (BOOT21/22): `DIAG fb_takeover pid=N res=Ok(())` only after
  this fix; before it every compositor pid exited 1.
- Fix (xv6-style, trap entry installs the hart id from the frame):
  - `rustos-kernel/src/arch/riscv64/frame.rs`: `RiscvTrapFrame`
    gains `hart_id: usize` at offset 288 (+ `_reserved` padding at
    296); `TRAP_FRAME_SIZE` 288 → 304; layout test updated.
  - `rustos-kernel/src/riscv_entry.rs`: trap entry does
    `ld tp, 288(t0)` right after `sd tp, 32(t0)` (save user tp
    first, then install hart id); return path unchanged (restores
    user tp).
  - `rustos-kernel/src/arch/riscv64/trap.rs`: `set_hart_sscratch`
    also writes the idle frame's `hart_id`; `handle_fault` S-mode
    branch dumps all 32 registers (lock-free Console).
  - `rustos-kernel/src/arch/riscv64/tasks.rs`: `create_worker`
    takes a `hart` param, sets the worker frame `hart_id`.
  - `rustos-kernel/src/arch/riscv64/interrupts.rs`: `add_user_task`
    sets `frame.hart_id = boot_hart()`.
  - `rustos-kernel/src/arch/riscv64/mod.rs`: corrected the false
    `set_hart_id` doc to describe the new discipline.
- Would bite on QEMU too (same trap-entry shape); the fix helps
  QEMU as well. Verified: `DIAG fb_takeover pid=6 res=Ok(())`
  and `pid=8 res=Ok(())` in emulator boots, and on QEMU (BOOT21).

### 1b. `Surface::solid` heap-allocated 256 KiB per test rect — compositor fix

- Diagnosis (from the compositor's own panic line, after 1a
  landed): `memory allocation of 256000 bytes failed`. The two
  test rectangles are 320x200, and `Surface::solid` allocated a
  `Vec<u32>` of `w*h` pixels — 320*200*4 = 256,000 bytes each —
  but the user heap is 64 KiB. The allocation could never
  succeed. (The Round 9 builder independently reached the same
  fix; their compositor commit is `967e97b`.)
- Fix: a solid surface is one colour, not a buffer.
  - `rustos-compositor/src/lib.rs`: `Surface` stores `color: u32`
    (one Bgr word) instead of `pixels: Vec<u32>`; `solid()` stores
    the colour, no allocation; `draw_words()` fills the area with
    the colour; module docs updated.
  - `rustos-compositor/src/bin/compositor.rs`: the panic handler
    now prints the panic message + location to stdout before
    `exit(1)` (temporary diagnostic that caught this bug).
- Host tests: compositor 21 passed, 0 failed; kernel 188 passed.
- Boot proof (`~/workspace/rv64-emu/boot9-diag5.log`, 2G steps):
  compositor pid 6 takes over (`Ok(())`), never panics, never
  exits; the shell answers `help`, `ls /`, `cat /hello.txt`,
  `uname`, `uptime`, `ls /etc`; ticks advance past 100.
  Repeated clean in `boot9-diag6.log` (same kernel, full 2G
  steps, no fault, no exit) and in `boot9-final.log` (the
  DIAG-free tree, full 2G steps: compositor pid 6 alive, shell
  answers everything, zero FAULT lines).

## Bug 2 — kernel fault `scause=0xc sepc=0x40120` (UNDER DIAGNOSIS, not yet fixed)

- Symptom: `riscv: FAULT scause=0xc (cause 12) sepc=0x40120
  stval=0x40120; halting` — an instruction fetch from the
  unmapped address 0x40120. Reproduced in 4 of 5 emulator boots
  (diag1–diag4); the last two (diag5, diag6) ran the full
  2G-step budget clean, so the fault is timing-dependent, not
  deterministic.
  0x40120 is numerically `KERNEL_ENTRY_SSTATUS` (SPP|SPIE|SUM)
  and also `0x40000 + 288` (the `hart_id` offset); the guest maps
  nothing at 0x40000, so any access there faults.
- What the register dumps establish: the faulting `sret` comes
  from the trap-entry return path or the user-entry stub (the
  only indirect jumps to a `sepc`); `ra` is a `switch_to_task`
  return, so the fault lands just after a task switch back in.
  The fault frame varies (init's frame in diag1/2, a
  worker-like frame with `kernel_sp=0` in diag3), so no single
  task's frame is corrupt. The emulator once reported the same
  address as a `LoadAccessFault (tval 0x40120)` taken to M-mode
  (`mtvec=0`, no handler) — the load/fault form varies, the
  address does not.
- Ruled out by diagnostics (all silent in the clean diag5 run):
  a bad `trap_frame` being installed by `switch()`/`enter()`
  (`check_trap_frame` in `switch_to_task`, `scheduler_block_ipc`,
  `exit_current_task`); a bad `sepc` in `sscratch`'s frame at
  trap-handler exit (`DIAG bad-sepc`); a bad `sscratch`
  (`DIAG bad-sscratch` — note the idle frame is 8-aligned, not
  16, so the check uses 8).
- Adjacent finding (separate bug, not Bug 2): the terminal (pid 7)
  deterministically faults in `compiler_builtins::memcpy`
  (`sepc=0x8701469a`, load from `stval=0x40028`, cause 13) — a
  userspace load from the same 0x40000 block. The kernel correctly
  kills only that task and init restarts it (pid 8). The terminal
  fault and the 0x40120 fault share the 0x40000 address family
  but the S-mode fault also occurs without a preceding terminal
  fault, so they are not the same trigger.
- Temporary diagnostics (marked DIAG, REMOVED before any push —
  the tree is clean now): `DIAG fb_takeover` in
  `arch/riscv64/syscall.rs`; `DIAG bad-sepc` / `DIAG bad-sscratch`
  in `arch/riscv64/trap.rs`; `check_trap_frame` + calls in
  `arch/riscv64/tasks.rs` and `arch/riscv64/interrupts.rs`. The
  compositor panic print was superseded by the Round 9 builder's
  hardened 256-byte stack-buffer panic handler (same file).
  Kept: the `FAULT frame sstatus/kernel_sp/hart_id` line in the
  S-mode fault dump (a genuine improvement, not a DIAG).

## Verification

- Kernel builds clean for `riscv64gc-unknown-none-elf`; host
  tests 188 passed, 0 failed. Compositor host tests 21 passed.
- Emulator boots (logs in `~/workspace/rv64-emu/`):
  `boot9-diag.log`, `boot9-diag2.log`, `boot9-diag3.log`,
  `boot9-diag4.log` (fault reproduced), `boot9-diag5.log`
  (clean 2G steps, compositor alive, shell fully responsive),
  `boot9-diag6.log` (repeat run).
- QEMU cross-check (on-box, BOOT21/22): the compositor alloc
  panic and the `fb_takeover Ok` lines reproduce there, so both
  Bug 1 fixes help QEMU too. No QEMU boot was run in the sandbox
  (no QEMU here); the 0x40120 fault has not been observed on
  QEMU yet.

## Push (queued for maintainer approval — DO NOT push without it)

Local kernel head is past `aa4180c` (fix rounds 1–8). Changed
files (RustOS workspace, `~/workspace/rust-os/`):
- `rustos-kernel/src/riscv_entry.rs` (trap entry tp install)
- `rustos-kernel/src/arch/riscv64/frame.rs` (hart_id, size 304)
- `rustos-kernel/src/arch/riscv64/trap.rs` (register dump,
  fault-frame line, bad-sepc/bad-sscratch DIAG — remove DIAG
  before push)
- `rustos-kernel/src/arch/riscv64/tasks.rs` (create_worker hart,
  check_trap_frame — remove DIAG before push)
- `rustos-kernel/src/arch/riscv64/interrupts.rs` (add_user_task
  hart_id, check_trap_frame calls — remove DIAG before push)
- `rustos-kernel/src/arch/riscv64/mod.rs` (set_hart_id doc)
- `rustos-kernel/src/arch/riscv64/syscall.rs` (fb_takeover DIAG —
  remove before push)
- `rustos-compositor/src/lib.rs` (Surface colour, no alloc)
- `rustos-compositor/src/bin/compositor.rs` (panic print)
- `rustos-kernel/target/.../debug/rustos-kernel` and
  `disk-riscv.img` are build outputs, not pushed (binaries
  cannot ride the snapshot push; the kernel embeds the user
  programs, rebuilt via `rustos-build build --arch riscv64`).
- Note: the Round 9 builder has its own local commits for the
  same compositor fix (`967e97b`) and storage/GPU/net fixes
  (`95f3720`); coordinate before pushing so the two lines do not
  collide.

## Bug 2 — 2026-12-26 round: trap-return SIE window (FIXED locally, boot proof owed)

Root-cause candidate found by code audit, not yet boot-proven:
the trap RETURN path in `riscv_entry.rs` restored registers
with interrupts possibly ON. `switch()`/`enter()` re-enable
SIE (`csrsi sstatus, 2`, fix round 3), so any task that
blocked or was preempted inside `riscv_trap_handler` resumes
at the return path with SIE=1. A timer interrupt landing
mid-restore re-enters trap entry with `sscratch` still
naming that task's frame and overwrites it: partially
restored registers, `sepc` = return-path PC, `sstatus` =
SPP|SPIE|SUM = `0x40120` (`KERNEL_ENTRY_SSTATUS` — the
exact Bug 2 fault address), and for a user task the nested
handler runs on the already-restored user `sp` (SPP reads
S, so no kernel-stack switch). The outer restore then
`sret`s from the overwritten frame. Timing-dependent,
varying frame shape, `ra` at a switch return — the Bug 2
signature. Round 4 closed this exact window in
`riscv_user_entry` (`csrci` first); the trap return was the
asymmetric remainder.

Fix: `csrci sstatus, 2` as the first return-path
instruction, immediately after `call riscv_trap_handler`.
Safe because `sret` takes SIE from the frame's SPIE
atomically. Pinned by host test
`trap_return_clears_sie_before_restoring_the_frame`
(frame.rs) and by disassembly of the riscv64 kernel ELF
(`jal riscv_trap_handler` at 0x8020014e, `csrci sstatus,2`
at 0x80200152, before any register restore). Kernel host
tests 250 passed. NOT boot-proven: needs emulator/QEMU
boots (the 4-of-5 repro rate makes a clean run of boots
meaningful evidence). The pid-6 compositor load fault may
share this mechanism (corrupted registers on resume); that
is a hypothesis until a boot says so.

Also this round: `rustos-memory` x86 `PageTable` gained
`#[repr(align(4096))]` — PTEs mask the low 12 address bits,
so an 8-aligned boxed table was walked at the wrong address
(nondeterministic `AlreadyMapped` in
`multiple_pages_and_tables`, failed in parallel gate,
passed alone; sv39 already aligned its tables). Host tests
27/27, ten consecutive runs.

## SIE per-task save/restore — 2026-12-27 round (FIXED locally, boot proof owed)

Next slice after Bug 2's trap-return `csrci`: the same window one
level up. Round 3 made riscv `switch()`/`enter()` re-enable SIE
unconditionally (`csrsi sstatus, 2` before `ret`), but every
switch path originates inside the trap handler (timer preemption,
yield, IPC block, exit), so a task suspended there resumed inside
the handler with SIE=1. A nested tick in that window re-enters
trap entry against the task's own frame and overwrites it
(`sepc` = handler PC, user context lost, trap return `sret`s back
into the handler), and a nested tick while the resumed handler
holds the scheduler lock spins on that lock forever on the same
hart. It also broke the documented "syscall gate runs with
interrupts off" invariant after any resume.

Fix: SIE is per-task saved state (`Context.sie`, offset 128,
after `satp_root`). `switch()` captures the outgoing task's SIE,
clears SIE for the whole swap (no trap mid-swap: incoming stack +
outgoing frame + scheduler already naming incoming), then
restores the incoming task's saved SIE conditionally before
`ret`; `enter()` clears + conditionally restores (no capture —
exiting context abandoned). Fresh kernel tasks default sie=1
(round 3's freeze stays fixed); `add_user_task` clears sie=0 for
a fresh user task so no trap can land in the entry stub before
its `sret` consumes the frame's user entry PC (round 4's window
shut at the switch too; stub frame SPIE=1 still starts the user
program with interrupts on). Handler-suspended tasks capture 0
and resume interrupts-off until their trap return.

Files: `rustos-scheduler/src/context.rs` (field, offset const +
compile assert, asm, docs, source-pinning test renamed
`riscv_switch_and_enter_save_and_restore_sie_in_asm`, offset
asserts), `rustos-kernel/src/arch/riscv64/interrupts.rs`
(`add_user_task` sie=0).

Gates: scheduler host 51/51, kernel host 250/250 (tokproof
receipts fnv1a64:960c7458dd0782ad / fnv1a64:bf7d974267a9f79c);
riscv64 + x86_64 kernel builds clean; disassembly of the riscv
ELF verified (`switch` 0x80232764: csrr/andi/srli/sd 0x80(a0)/
csrci … ld 0x80(a1)/beqz/csrsi/ret; `enter` 0x80232724: csrci
first, ld 0x80(a0)/beqz/csrsi/ret). NOT boot-proven: needs
emulator/QEMU boots, same proof run as Bug 2's trap-return fix.
No push (held); local only.

## x86 IF audit + stale SIE docs — 2026-12-29 round (local, no push)

Audit of the x86 mirror of the riscv SIE rounds: x86
`switch()`/`enter()` never touch IF, and that is correct, not a
missing save/restore. Every x86 switch originates in an interrupt
gate (IF clear); a resumed task returns into the handler and its
`iretq` restores IF from the trap frame; a fresh ring-3 task's
`iretq` frame carries IF=1 (`INITIAL_RFLAGS` 0x202); the one fresh
kernel task (`worker_entry`, tasks.rs) `sti`s first thing. The
hazard would be a well-meant copy of riscv round 3 — unconditional
`sti` before `ret` resuming handler-suspended tasks with IF=1
(nested tick on handler stack, scheduler-lock spin).

Changes: host test `x86_switch_and_enter_never_touch_if_in_asm`
(scheduler context.rs) pins no sti/cli/pushfq/popfq in either x86
naked body + IF contract documented in module safety docs; stale
docs fixed where frame.rs/riscv_entry.rs still described round 3's
unconditional `csrsi` as the current mechanism (now per-task
`Context.sie`, 2026-12-27; trap-return csrci noted as
defence-in-depth). No asm/behaviour change.

Gates: scheduler host 52/52 (was 51), kernel host 250/250
(`cargo test --target x86_64-unknown-linux-gnu`). Disk 119G free
of 150G, no cleanup needed. NOT boot-proven (no behaviour change
to prove); prior on-box proofs still owed: arena `-m 2048M` boot,
initramfs verdict, Bug 2 + per-task SIE emulator/QEMU boots.
No push (held); local only.

## Idle-loop unguarded locks — 2026-12-29 round (FIXED locally, boot proof owed)

Same Batch 8 wedge class the console locks got `IrqGuard` for,
found in the helpers the x86 idle loop calls with IF=1:
`has_live_user_task()` took the `SCHEDULER` lock unguarded (timer
IRQ handler takes the same lock) and `pop_key_event()` /
`keyboard_dropped()` took `KEYBOARD_IRQ` unguarded (keyboard IRQ
handler likewise). An IRQ landing while idle held either lock
spins in the handler with idle suspended underneath it — silent
wedge, no fault. Window is tiny per call but idle calls
`has_live_user_task()` on every wakeup (~100 Hz) forever. The
module docs already stated the rule for `TIMER_IRQ` (hence the
lock-free `TOTAL_TICKS`); these three helpers were the missed
instance. `drain_serial_input` was already guarded.

Fix at the helper, not the call site, so any preemptible caller
is safe and trap-context callers are unaffected (guard
save/restore leaves IF/SIE clear): x86 `pop_key_event`,
`keyboard_dropped`, `has_live_user_task` hold `IrqGuard` before
locking; riscv `has_live_user_task` mirrors it (today's caller
`console::drain_rx` is trap-context, SIE clear, guard is a
no-op there). Pinned by source-order host tests
`idle_loop_lock_helpers_hold_irq_guard_before_locking` (x86) and
`has_live_user_task_holds_irq_guard_before_locking` (riscv twin).

Gates: kernel host 252/252 (was 250, +2 pins; tokproof
fnv1a64:01acb122c8df98cd); `cargo check` clean for
riscv64gc-unknown-none-elf and x86_64-unknown-none. Scheduler
untouched (52/52 stands). NOT boot-proven; prior on-box proofs
still owed: arena `-m 2048M` boot, initramfs verdict, Bug 2 +
per-task SIE emulator/QEMU boots. No push (held); local only.

## Panic/fatal-fault path could wedge or be scheduled away — 2026-12-29 round (FIXED locally, boot proof owed)

Same wedge family as the idle-loop lock round, in the last
place it can hide: the report path itself. Two holes, both
arches:

1. **Blocking console locks in the report.** x86 panic handler
   and the ring-0 fault reporters (`report_exception`, #GP,
   #PF) printed through the normal `println!`/`serial_println!`,
   which block on `WRITER`/`SERIAL1`/`FBCON`. A panic/fault
   *inside* a print (the `unwrap`/`expect` in `_print`, a fault
   on the framebuffer write itself) holds one of those locks in
   the faulting context — the reporter then spins on its own
   lock forever and no report reaches any console.
2. **Interrupts left on.** A panic from preemptible code
   (idle/worker, IF/SIE=1) printed, then `hlt_loop` halted with
   interrupts still enabled: `hlt`/`wfi` wakes on the next tick
   and the handler schedules other tasks — the machine keeps
   running, user tasks included, after its own panic report.
   (Fatal-exception callers already had IF clear via the
   interrupt gate; the panic path did not.)

Fix: panic/fatal prints are try-lock-and-drop variants
(`vga::_print_panic`, `serial::_print_panic`,
`fbcon::write_fmt_panic`, macros `println_panic!` /
`serial_println_panic!`; no `IrqGuard`, whose drop would
re-enable interrupts); both panic handlers disable interrupts
first and never restore (riscv already bypassed `PRINT_LOCK`
with the lock-free `Console` + try-lock mirror — kept; other
harts are not stopped, no IPI halt yet, noted in the handler
docs); `hlt_loop` disables interrupts before halting on both
arches as defence in depth for every fatal caller.
`kill_user_task` deliberately keeps blocking prints: a ring-3
fault cannot hold a console lock and console holders are
non-preemptible under `IrqGuard`, so no suspended holder
exists there.

Gates: kernel host 253/253 (was 252, +1 source-pin test
`panic_paths_disable_interrupts_and_never_block_on_console_locks`;
tokproof fnv1a64:46937b1de921e1c1); `cargo check` + `cargo
build` clean for riscv64gc-unknown-none-elf and
x86_64-unknown-none (panic handlers only compile there). NOT
boot-proven; prior on-box proofs still owed: arena `-m 2048M`
boot, initramfs verdict, Bug 2 + per-task SIE emulator/QEMU
boots. No push (held); local only.

## Duplicate task id / id exhaustion — 2026-12-29 round (FIXED locally, boot proof owed)

Same boot23 pid-collision class, at the scheduler boundary the
kernel's pid bump never covered: `Scheduler::add_existing`
accepted a task whose id was already in the list. `task(id)`,
`current`, and `context_switch` all resolve by first match, so
the duplicate record was unreachable by id while the
round-robin scan could still pick it. The hand-picked-id
callers (`init_hart_tasks`: idle 0 / worker-a 1 / worker-b 2
per hart; x86 `init_tasks`: idle 0) had no guard at all — a
double init of one hart silently doubled its task list. The
counters also wrapped: `add_existing(u64::MAX)`, `next_task_id`
over a MAX id, and `add_task` past MAX all did `+ 1`, which in
a release build wraps to 0 — idle's id.

Fix: `add_existing` panics on a duplicate id, list unchanged
(fail stop over silent corruption; the riscv `add_user_task`
bump already guarantees uniqueness on that path, so no live
caller trips it). `add_task`/`add_user_task` allocate through
`alloc_id`, which panics if the candidate is already present
and saturates the counter at `u64::MAX` (assignable once, then
the presence check fires). `next_task_id` saturates instead of
wrapping, and the kernel's uniqueness bump in riscv
`add_user_task` is `checked_add` + expect, so exhaustion can
never walk back into id 0.

Files: `rustos-scheduler/src/scheduler.rs` (`alloc_id`,
`add_existing`/`next_task_id` guards + docs, tests
`add_existing_rejects_a_duplicate_id_and_leaves_the_list_unchanged`
and `id_exhaustion_fails_stop_instead_of_wrapping_to_idle`),
`rustos-kernel/src/arch/riscv64/interrupts.rs` (checked bump).

Gates: scheduler host 54/54 (was 52, +2); kernel host 253/253;
`cargo build` clean for riscv64gc-unknown-none-elf and
x86_64-unknown-none; clippy warnings all pre-existing, none in
changed lines; `cargo fmt --check` drift pre-existing
(context.rs etc.), new code formatted. Disk: df 117G free of
150G but quota ENOSPC hit the scheduler doctest temp file;
cleaned only this project's `target/*/debug/incremental` +
`examples` (~593 MB), then write-ok and all gates ran. NOT
boot-proven (no live-path behaviour change; duplicate init
would now panic instead of doubling); prior on-box proofs
still owed: arena `-m 2048M` boot, initramfs verdict, Bug 2 +
per-task SIE emulator/QEMU boots. No push (held); local only.
