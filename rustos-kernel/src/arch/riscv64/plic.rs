//! The PLIC driver (Phase 2 of the RISC-V port): one S-mode
//! context per hart (report §4).
//!
//! Register map (all u32, volatile MMIO, offsets from the PLIC
//! base, for S-mode context `C` — see `smp::plic_s_context`):
//!
//! | Offset | What it is |
//! |---|---|
//! | `4 * irq` | Priority of `irq` (0 = never interrupt) |
//! | `0x2000 + 0x80*C + 4 * (irq / 32)` | Enable bits, S-mode context `C` |
//! | `0x200000 + 0x1000*C` | Priority threshold, S-mode context `C` |
//! | `0x200004 + 0x1000*C` | Claim / complete, S-mode context `C` |
//!
//! Context `2*hart+1` is S-mode on hart `hart` (context 0 is
//! M-mode on hart 0, context 1 is S-mode on hart 0). The
//! claim/complete handshake is the PLIC's EOI: `claim` returns the
//! highest-priority pending IRQ and marks it in-service; the
//! handler must `complete` the same number when done, or the line
//! stays claimed and never fires again. UART0 is IRQ 10, the
//! virtio-mmio slots are IRQ 1–8.
//!
//! The controller is programmed for ONE context — the boot hart's
//! (Defect 1 blast radius: the old code hardcoded context 1, so
//! with boot hart 1 the PLIC was programmed for hart 0's context
//! and no external interrupt was ever delivered to the running
//! hart). The boot code passes the boot hart's context
//! (`smp::plic_s_context(boot_hart)`); `new` keeps context 1 for
//! the host tests.
//!
//! Pure register math over a base address — no CSR access, no riscv
//! asm — so host tests drive the real controller against a fake
//! MMIO window (see the tests).

use rustos_hal::InterruptController;

/// UART0's PLIC interrupt line.
pub const IRQ_UART0: u32 = 10;

/// The interrupt controller: the PLIC on riscv, over volatile MMIO.
/// The base comes from the DTB (`riscv,plic0` node) — the
/// `PLIC_BASE` constant in `super` is the QEMU `virt` value, used
/// only when the DTB has no PLIC node. `context` is the S-mode
/// PLIC context this controller programs (`2*hart+1` for the hart
/// that claims — see `smp::plic_s_context`).
pub struct RiscvInterruptController {
    base: usize,
    context: usize,
}

impl RiscvInterruptController {
    /// A controller over the PLIC at `base`, for S-mode context 1
    /// (hart 0). Kept for the host tests; the boot code uses
    /// [`new_for_context`](Self::new_for_context) with the boot
    /// hart's context.
    pub const fn new(base: usize) -> Self {
        Self::new_for_context(base, 1)
    }

    /// A controller over the PLIC at `base`, for S-mode context
    /// `context` (`2*hart+1` — see `smp::plic_s_context`). The
    /// boot code passes the boot hart's context
    /// (`smp::plic_s_context(boot_hart)`); the host tests pass
    /// the context number directly, so this file stays
    /// self-contained (it is also compiled on the host through a
    /// `#[path]` alias, where `super::smp` does not exist).
    pub const fn new_for_context(base: usize, context: usize) -> Self {
        Self { base, context }
    }

    /// This controller's PLIC base (for the boot line).
    pub const fn base(&self) -> usize {
        self.base
    }

    /// This controller's S-mode PLIC context.
    pub const fn context(&self) -> usize {
        self.context
    }

    /// Enable-bits base for this controller's context
    /// (`0x2000 + 0x80*C`).
    const fn enable_base(&self) -> usize {
        0x2000 + 0x80 * self.context
    }

    /// Priority-threshold offset for this controller's context
    /// (`0x200000 + 0x1000*C`).
    const fn threshold_offset(&self) -> usize {
        0x200000 + 0x1000 * self.context
    }

    /// Claim / complete offset for S-mode context `context`
    /// (`0x200004 + 0x1000*C`) — the context-parameterised form
    /// `claim_in_context` / `complete_in_context` use (fix round
    /// 10: the trap handler claims from the trapping hart's
    /// context, which is not necessarily this controller's stored
    /// boot context).
    const fn claim_offset_for(context: usize) -> usize {
        0x200004 + 0x1000 * context
    }

    fn read(&self, offset: usize) -> u32 {
        unsafe { core::ptr::read_volatile((self.base + offset) as *const u32) }
    }

    fn write(&self, offset: usize, value: u32) {
        unsafe { core::ptr::write_volatile((self.base + offset) as *mut u32, value) }
    }

    /// Priority register offset for `irq`.
    const fn priority_offset(irq: u32) -> usize {
        4 * irq as usize
    }

    /// Enable-register offset + bit for `irq` (this controller's
    /// context).
    const fn enable_offset_bit(&self, irq: u32) -> (usize, u32) {
        (
            self.enable_base() + 4 * (irq as usize / 32),
            1 << (irq % 32),
        )
    }
}

impl InterruptController for RiscvInterruptController {
    fn init(&mut self) {
        // Threshold 0: every enabled interrupt (priority >= 1) can
        // fire. Priority 1 for the lines the kernel uses — UART0
        // and the virtio slots. Priority 0 would mean "never
        // interrupt", so a line left at 0 is silently dead.
        self.write(self.threshold_offset(), 0);
        for irq in 1..=8 {
            self.write(Self::priority_offset(irq), 1);
        }
        self.write(Self::priority_offset(IRQ_UART0), 1);
    }

    fn enable_irq(&mut self, irq: u32) {
        // Priority 1, idempotent (a line whose priority is already
        // 1 stays 1).
        self.write(Self::priority_offset(irq), 1);
        let (offset, bit) = self.enable_offset_bit(irq);
        let cur = self.read(offset);
        self.write(offset, cur | bit);
    }

    fn claim(&mut self) -> Option<u32> {
        self.claim_in_context(self.context)
    }

    fn complete(&mut self, irq: u32) {
        self.complete_in_context(self.context, irq);
    }
}

impl RiscvInterruptController {
    /// Claim from an explicit S-mode context (fix round 10): the
    /// context of the hart that actually took the interrupt
    /// (`smp::plic_s_context(current_hart)`), which is not
    /// necessarily this controller's stored (boot) context — the
    /// boot23 kernel's `BOOT_HART` read stale, so the trap handler
    /// must never route a claim through a stored boot context it
    /// cannot trust. A hart only takes an external interrupt when
    /// its own context has an enabled IRQ, so the claiming context
    /// is by construction the context that fired. The stored
    /// context still serves `init` / `enable_irq` (the boot code
    /// programs the boot hart's enables once).
    pub fn claim_in_context(&mut self, context: usize) -> Option<u32> {
        // 0 means "no interrupt pending".
        match self.read(Self::claim_offset_for(context)) {
            0 => None,
            irq => Some(irq),
        }
    }

    /// Complete `irq` in an explicit S-mode context (fix round 10):
    /// the same context the claim came from — completing in any
    /// other context would leave the interrupt in-service on the
    /// hart that took it, and the PLIC would re-assert it forever.
    pub fn complete_in_context(&mut self, context: usize, irq: u32) {
        // Same contract as `complete` (see above): a complete for
        // an irq that was never claimed is ignored, never a panic
        // — the write itself is harmless: the PLIC ignores a
        // complete for an irq that is not in-service.
        self.write(Self::claim_offset_for(context), irq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Enable bits for S-mode context 1 (hart 0): `0x2000 + 0x80*1`.
    const PLIC_ENABLE_BASE: usize = 0x2080;
    /// Priority threshold for S-mode context 1 (hart 0): `0x200000 + 0x1000*1`.
    const PLIC_THRESHOLD: usize = 0x201000;
    /// Claim / complete register for S-mode context 1 (hart 0):
    /// `0x200004 + 0x1000*1`.
    const PLIC_CLAIM: usize = 0x201004;

    /// A fake PLIC MMIO window: big enough to cover the claim
    /// register at 0x207004 (context 7, boot hart 3 — about 2 MiB
    /// of u32s). Held as a boxed slice — `vec!` allocates it on
    /// the heap directly, so no 2 MiB array literal ever sits on
    /// the test thread's stack (that overflowed it).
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

    #[test]
    fn init_sets_threshold_and_priorities() {
        let window = Window::new();
        let mut plic = RiscvInterruptController::new(window.base());
        plic.init();
        assert_eq!(window.read(PLIC_THRESHOLD), 0);
        assert_eq!(window.read(4 * IRQ_UART0 as usize), 1);
        for irq in 1..=8 {
            assert_eq!(window.read(4 * irq as usize), 1);
        }
        // Nothing is enabled yet — init only sets priorities.
        assert_eq!(window.read(PLIC_ENABLE_BASE), 0);
    }

    #[test]
    fn enable_irq_sets_the_right_bit() {
        let window = Window::new();
        let mut plic = RiscvInterruptController::new(window.base());
        plic.init();
        plic.enable_irq(IRQ_UART0);
        // Context-1 enable word 0, bit 10.
        assert_eq!(window.read(PLIC_ENABLE_BASE), 1 << 10);
        // Priority (re)written to 1.
        assert_eq!(window.read(4 * IRQ_UART0 as usize), 1);
        // Enabling a second line ORs its bit in, it does not clear
        // the first.
        plic.enable_irq(1);
        assert_eq!(window.read(PLIC_ENABLE_BASE), (1 << 10) | (1 << 1));
    }

    #[test]
    fn claim_complete_handshake_over_mmio() {
        let mut window = Window::new();
        let mut plic = RiscvInterruptController::new(window.base());
        plic.init();
        plic.enable_irq(IRQ_UART0);
        // Nothing pending: claim is None.
        assert_eq!(plic.claim(), None);
        // The hardware presents IRQ 10 in the claim register.
        window.write(PLIC_CLAIM, IRQ_UART0);
        assert_eq!(plic.claim(), Some(IRQ_UART0));
        // Completing writes the number back to the same register.
        plic.complete(IRQ_UART0);
        assert_eq!(window.read(PLIC_CLAIM), IRQ_UART0);
        // Completing an irq that was never claimed does not panic
        // (the trait contract) — it just writes.
        plic.complete(99);
        assert_eq!(window.read(PLIC_CLAIM), 99);
    }

    #[test]
    fn boot_hart_one_programs_context_three() {
        // Defect 1 blast radius: the boot hart is 1 (the QEMU
        // run that produced the diagnosis), so the PLIC must be
        // programmed for S-mode context 3 (`2*1+1`), not the old
        // hardcoded context 1 — otherwise UART RX and
        // virtio-input IRQs are never delivered to the running
        // hart. The context-3 offsets are enable 0x2180,
        // threshold 0x203000, claim 0x203004.
        let mut window = Window::new();
        // Context 3 is `smp::plic_s_context(1)` — the boot
        // hart-1 context (its formula is pinned by the smp host
        // test `plic_s_context_is_two_per_hart`).
        let mut plic = RiscvInterruptController::new_for_context(window.base(), 3);
        assert_eq!(plic.context(), 3);
        // Sentinel the context-1 registers first: the window is
        // zero-initialised, so a plain "reads 0" would not prove
        // the controller stayed off them.
        window.write(PLIC_THRESHOLD, 0xdead);
        window.write(PLIC_ENABLE_BASE, 0xbeef);
        plic.init();
        // Threshold written at the context-3 address, NOT the
        // context-1 one — the old code would have written 0x201000.
        assert_eq!(window.read(0x203000), 0);
        assert_eq!(window.read(PLIC_THRESHOLD), 0xdead);
        // Priorities are context-independent (still set).
        assert_eq!(window.read(4 * IRQ_UART0 as usize), 1);
        plic.enable_irq(IRQ_UART0);
        // Context-3 enable word 0, bit 10 — at 0x2180, and the
        // context-1 enable word keeps its sentinel.
        assert_eq!(window.read(0x2180), 1 << 10);
        assert_eq!(window.read(PLIC_ENABLE_BASE), 0xbeef);
        // Claim/complete go through the context-3 register.
        window.write(0x203004, IRQ_UART0);
        assert_eq!(plic.claim(), Some(IRQ_UART0));
        plic.complete(IRQ_UART0);
        assert_eq!(window.read(0x203004), IRQ_UART0);
        // And a claim presented in the context-1 register is
        // invisible to a context-3 controller (that register
        // belongs to hart 0).
        window.write(PLIC_CLAIM, IRQ_UART0);
        window.write(0x203004, 0);
        assert_eq!(plic.claim(), None);
    }

    #[test]
    fn claim_in_context_reads_the_claiming_harts_register() {
        // Fix round 10: the boot23 storm — the trap handler
        // declined on a stale `BOOT_HART` instead of claiming, so
        // the PLIC re-asserted forever. The handler now claims
        // from the CURRENT hart's context, which may differ from
        // the controller's stored (boot) context. Pin that a claim
        // presented on context 7's register is invisible to the
        // stored-context `claim()` of a context-3 controller, and
        // visible to `claim_in_context(7)` — and that completing
        // there writes the context-7 register, not the stored one.
        let mut window = Window::new();
        let mut plic = RiscvInterruptController::new_for_context(window.base(), 3);
        // Context 7 (boot hart 3): claim register 0x207004.
        window.write(0x207004, IRQ_UART0);
        assert_eq!(plic.claim(), None);
        assert_eq!(plic.claim_in_context(7), Some(IRQ_UART0));
        plic.complete_in_context(7, IRQ_UART0);
        assert_eq!(window.read(0x207004), IRQ_UART0);
        // The stored context-3 claim register was never touched.
        assert_eq!(window.read(0x203004), 0);
        // And the plain `complete()` still targets the stored
        // context.
        plic.complete(IRQ_UART0);
        assert_eq!(window.read(0x203004), IRQ_UART0);
        assert_eq!(window.read(0x207004), IRQ_UART0);
    }
}
