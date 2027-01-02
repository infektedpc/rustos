//! Periodic-print cadence (fix rounds 5–6): how often the riscv64
//! kernel's recurring serial lines may print.
//!
//! The on-box complaint, verbatim in spirit: the output scrolls by so
//! fast nobody can see anything. The worker-flood fix (kernel
//! `ae674cc`) capped each worker's `sched:` line at once per
//! second — but with two workers on four harts that is still eight
//! lines a second, plus the per-second `tick` line and the
//! five-second uptime lines, and the shell's own output drowns
//! between them. Round 5 (kernel `b9e2f40`) slowed every periodic
//! source to once every 10 s — much calmer, but the on-box
//! verdict was that it never calms down: a line still appears
//! every second or so forever, staggered across sources. So
//! round 6 changes the policy from "slow" to "once": every
//! periodic source now prints exactly once, at ~1 s (the proof of
//! life at boot), and then never again. The kernel goes fully
//! quiet after boot; liveness after that is proven by the shell
//! itself (the prompt responds, the `uptime` builtin).
//!
//! Pure — no CSR access, no asm, no allocation — so this file is
//! aliased into `arch` for host tests (see `arch/mod.rs`): the
//! cadence the kernel prints at is the same code the host tests
//! drive, and a cadence drift fails a host test instead of
//! flooding the serial log on the boot.
//!
//! The three periodic sources (all in the riscv64 backend):
//! * the worker `sched:` lines (`tasks::worker_a_entry` /
//!   `worker_b_entry`) — one per worker per hart, via
//!   [`should_periodic_print`];
//! * the idle-loop uptime lines (`tasks::idle_loop_for` /
//!   `secondary_idle_loop`, the `gpu:` stats line rides the same
//!   gate) — one per hart, via [`should_periodic_print`];
//! * the shared `riscv: hart N tick N` line
//!   (`trap::handle_timer`) — once, via [`should_tick_print`].
//!
//! Everything else the kernel prints is an event (boot lines,
//! faults, service deaths/restarts, device lines) and is
//! untouched by this module.

/// Timer ticks per second: the 100 Hz timer.
pub const TICKS_PER_SECOND: u64 = 100;

/// The one and only periodic print, in ticks: 100 (1 s) — the
/// proof of life at boot. After that, the source never prints
/// again.
pub const FIRST_PERIODIC_PRINT_TICKS: u64 = TICKS_PER_SECOND;

/// Should a per-hart periodic source print at `ticks`, given it
/// last printed at `last_printed` (0 = never printed)? Exactly
/// once: the first check at or after 100 ticks (1 s) prints, and
/// the caller records that tick in `last_printed`, so every later
/// check answers false. A source that starts late (its first
/// check already past 100 ticks) prints at once.
pub fn should_periodic_print(ticks: u64, last_printed: u64) -> bool {
    last_printed == 0 && ticks >= FIRST_PERIODIC_PRINT_TICKS
}

/// Should the shared tick line print at `ticks`? Exactly once,
/// at tick 100 (1 s). Tick 0 never prints — no tick has happened
/// yet. The timer handler runs every tick, so the exact-100
/// check cannot be skipped past.
pub fn should_tick_print(ticks: u64) -> bool {
    ticks == FIRST_PERIODIC_PRINT_TICKS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadence_is_print_once_with_a_one_second_first_print() {
        assert_eq!(TICKS_PER_SECOND, 100);
        assert_eq!(FIRST_PERIODIC_PRINT_TICKS, 100);
    }

    #[test]
    fn periodic_print_fires_once_then_never_again() {
        // Before the 1 s mark: nothing.
        assert!(!should_periodic_print(0, 0));
        assert!(!should_periodic_print(99, 0));
        // The one print, at 1 s.
        assert!(should_periodic_print(100, 0));
        // After it printed (caller recorded last_printed = 100):
        // never again, not at 10 s, not at 100 s, not ever.
        assert!(!should_periodic_print(101, 100));
        assert!(!should_periodic_print(1100, 100));
        assert!(!should_periodic_print(100_000, 100));
        // A source that starts late prints at once — once.
        assert!(should_periodic_print(1500, 0));
        assert!(!should_periodic_print(1501, 1500));
    }

    #[test]
    fn tick_print_fires_once_at_100_only() {
        assert!(!should_tick_print(0));
        assert!(!should_tick_print(99));
        assert!(should_tick_print(100));
        assert!(!should_tick_print(101));
        assert!(!should_tick_print(999));
        assert!(!should_tick_print(1000));
        assert!(!should_tick_print(2000));
        assert!(!should_tick_print(100_000));
    }
}
