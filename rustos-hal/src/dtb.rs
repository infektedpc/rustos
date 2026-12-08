//! Devicetree parsing (Phase 1 of the RISC-V port).
//!
//! On RISC-V there is no UEFI `BootInfo`: OpenSBI hands the kernel
//! a pointer to a flattened devicetree (DTB) in `a1`, and the kernel
//! reads the machine description out of it — RAM base/size from the
//! `/memory` node, the serial console address from the `ns16550a`
//! node, the PLIC address from the `riscv,plic0` node, the CPU's
//! ISA string (for Sstc detection, Phase 2) from the first `cpu`
//! node, and the virtio-mmio slots (Phase 5) from the
//! `virtio,mmio` nodes.
//!
//! The parse lives here, not in the kernel's riscv64 module, for
//! one reason: **host tests**. The kernel's `arch/riscv64` module
//! only compiles for `riscv64`, and there is no riscv test harness
//! to run host tests under — a DTB parser there could only be proven
//! on the box. This module is pure byte handling over `&[u8]`, so
//! it compiles for the host too, and the tests below drive it
//! against a synthetic QEMU-`virt`-shaped DTB built by hand. The
//! kernel's `boot_hand_from_dtb` (`rustos-kernel`, `arch/riscv64`)
//! is a thin wrapper: it bounds the DTB slice from the header's
//! totalsize and calls [`parse_dtb`].
//!
//! The parser itself is the [`fdt`] crate (0.1, pure Rust,
//! `#![no_std]`, zero dependencies) — the same crate the scoping
//! report names. This module adds the RustOS view on top of it:
//! which nodes matter, what a missing node means, and the ISA-string
//! handling (fixed buffer, no allocation — the kernel has no heap
//! when this runs).

use fdt::Fdt;

/// How many virtio-mmio slots [`DtbInfo`] records. QEMU `virt`
/// has 8 (0x10001000 + 0x1000 * n, IRQ 1 + n); a tree with more
/// still parses — the extras are ignored.
pub const MAX_VIRTIO_SLOTS: usize = 8;

/// What the DTB says about the machine: the values the kernel needs
/// at boot, in arch-independent form. Built by [`parse_dtb`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtbInfo {
    /// Base of usable RAM (`/memory` node's first region).
    pub ram_base: usize,
    /// Length of usable RAM, in bytes.
    pub ram_len: usize,
    /// Serial console address (first `ns16550a` node's `reg`).
    pub uart_base: usize,
    /// PLIC address (`riscv,plic0` node's `reg`), if the tree has
    /// one. `None` is not an error — Phase 1 does not need the PLIC
    /// (it is Phase 2's), and a tree without one still boots.
    pub plic_base: Option<usize>,
    /// The first CPU's `riscv,isa` string, truncated to 64 bytes.
    /// Empty when the tree has no `cpu` node or no `riscv,isa`
    /// property — also not an error (Sstc detection just answers
    /// "no" then).
    pub isa: [u8; 64],
    /// How many bytes of [`DtbInfo::isa`] are valid.
    pub isa_len: usize,
    /// The platform timebase frequency, in Hz, from the `/cpus`
    /// node's `timebase-frequency` property (10 MHz on QEMU `virt`).
    /// `None` when the tree has no such property — the kernel then
    /// assumes 10 MHz and says so (Phase 2's timer needs the
    /// timebase to arm a 10 ms deadline: `timebase / 100`).
    pub timebase_hz: Option<u64>,
    /// How many `cpu` nodes the `/cpus` node has (Phase 8, SMP):
    /// the number of harts QEMU `virt` offers. 1 on a `-smp 1`
    /// (default) boot, 4 on `-smp 4`. The kernel starts harts
    /// `1..cpu_count` (hart 0 is the boot hart) and assumes the
    /// hart ids are the contiguous `0..cpu_count` — true on QEMU
    /// `virt`, where the `cpu@N` nodes carry `reg = N`; a tree
    /// whose ids are not contiguous still boots, and a missing
    /// hart reports a failed `hart_start` instead of hanging
    /// (see `rustos-kernel`, `arch::riscv64::smp`).
    pub cpu_count: usize,
    /// VirtIO-mmio slots (`compatible = "virtio,mmio"` nodes), in
    /// DTB order: `(base address, PLIC IRQ)`. Only the first
    /// [`DtbInfo::virtio_count`] entries are valid; the rest are
    /// `(0, 0)`. Empty when the tree has no virtio nodes — not an
    /// error (the kernel then has no disk; Phase 5's mount
    /// reports it). An IRQ of 0 means the tree described no
    /// interrupt for the slot — the kernel probes the slot anyway
    /// (polling does not need the IRQ until a later phase).
    pub virtio_slots: [(usize, u32); MAX_VIRTIO_SLOTS],
    /// How many entries of [`DtbInfo::virtio_slots`] are valid.
    pub virtio_count: usize,
}

impl DtbInfo {
    /// The ISA string as text (`""` when the tree had none).
    pub fn isa_str(&self) -> &str {
        core::str::from_utf8(&self.isa[..self.isa_len]).unwrap_or("")
    }

    /// The virtio-mmio slots in DTB order (the valid prefix of
    /// [`DtbInfo::virtio_slots`]).
    pub fn virtio(&self) -> &[(usize, u32)] {
        &self.virtio_slots[..self.virtio_count]
    }

    /// True when the ISA string lists the `sstc` extension (the
    /// supervisor-timer CSR, report §4): the multi-letter extensions
    /// are the `_`-separated segments after the base `rv64…` prefix,
    /// so this checks whole segments, not substrings — `sstc`
    /// inside some longer extension name does not count.
    pub fn has_sstc(&self) -> bool {
        self.isa_str().split('_').any(|ext| ext == "sstc")
    }
}

/// Why a DTB parse failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtbError {
    /// The DTB pointer itself was null (no blob handed over).
    NullPointer,
    /// The header's magic is not `0xd00dfeed`.
    BadMagic,
    /// The buffer is shorter than the header's totalsize (or too
    /// short to hold a header at all).
    TooSmall,
    /// No `/memory` node in the tree.
    NoMemoryNode,
    /// The `/memory` node has no usable `reg` property.
    NoMemoryReg,
    /// No node with `compatible = "ns16550a"` in the tree.
    NoUartNode,
    /// The UART node has no usable `reg` property.
    NoUartReg,
}

impl From<fdt::FdtError> for DtbError {
    fn from(e: fdt::FdtError) -> Self {
        match e {
            // BadPtr cannot happen from a slice (it is the
            // `from_ptr` path); treat it like a short buffer.
            fdt::FdtError::BadMagic => DtbError::BadMagic,
            fdt::FdtError::BufferTooSmall | fdt::FdtError::BadPtr => DtbError::TooSmall,
        }
    }
}

/// Parse a devicetree blob and pull out the values RustOS needs at
/// boot: RAM from `/memory`, the UART from `ns16550a`, the PLIC
/// from `riscv,plic0` (optional), and the ISA string from the first
/// CPU (optional). Pure function over bytes — no allocation, no
/// hardware access — so host tests can drive it directly.
pub fn parse_dtb(bytes: &[u8]) -> Result<DtbInfo, DtbError> {
    let fdt = Fdt::new(bytes)?;
    // RAM: the `/memory` node's first region. `find_node` ignores
    // the `@address` suffix, so "/memory" matches
    // `memory@80000000` on QEMU's `virt` machine.
    let memory = fdt.find_node("/memory").ok_or(DtbError::NoMemoryNode)?;
    let region = memory
        .reg()
        .and_then(|mut regions| regions.next())
        .ok_or(DtbError::NoMemoryReg)?;
    let ram_base = region.starting_address as usize;
    let ram_len = region.size.ok_or(DtbError::NoMemoryReg)?;
    // UART: the first node compatible with the 16550. On `virt`
    // that is UART0 at 0x10000000, IRQ 10.
    let uart = fdt
        .find_compatible(&["ns16550a"])
        .ok_or(DtbError::NoUartNode)?;
    let uart_base = uart
        .reg()
        .and_then(|mut regs| regs.next())
        .map(|r| r.starting_address as usize)
        .ok_or(DtbError::NoUartReg)?;
    // PLIC: optional in Phase 1 (Phase 2's driver reads it).
    let plic_base = fdt.find_compatible(&["riscv,plic0"]).and_then(|plic| {
        plic.reg()
            .and_then(|mut regs| regs.next())
            .map(|r| r.starting_address as usize)
    });
    // ISA string: the first CPU's `riscv,isa` property, copied
    // into a fixed buffer (no heap at boot). Longer than 64 bytes
    // truncates — the QEMU string is ~30.
    let mut isa = [0u8; 64];
    let mut isa_len = 0usize;
    if let Some(cpu) = fdt.cpus().next() {
        if let Some(prop) = cpu.property("riscv,isa") {
            if let Some(s) = prop.as_str() {
                let bytes = s.as_bytes();
                let n = bytes.len().min(isa.len());
                isa[..n].copy_from_slice(&bytes[..n]);
                isa_len = n;
            }
        }
    }
    // Timebase frequency: the `/cpus` node's `timebase-frequency`
    // property (a single u32, Hz). QEMU `virt` sets 10 MHz — the
    // rate the `time` CSR runs at, and the rate the Sstc/SBI-TIME
    // deadline is measured in. Absent on a tree that never
    // describes it: the kernel assumes 10 MHz then (Phase 2).
    let timebase_hz = fdt
        .find_node("/cpus")
        .and_then(|cpus| cpus.property("timebase-frequency"))
        .and_then(|prop| prop.as_usize())
        .map(|hz| hz as u64);
    // Hart count (Phase 8, SMP): how many `cpu` nodes the tree
    // has. `fdt.cpus()` iterates them in DTB order; a tree with
    // no `/cpus` node at all counts 0, and the kernel treats that
    // as a single-hart boot (the boot hart is hart 0 regardless).
    let cpu_count = fdt.cpus().count();
    // VirtIO-mmio slots: every node compatible with "virtio,mmio",
    // in DTB order, with its `reg` base and its first `interrupts`
    // cell (the PLIC IRQ). QEMU `virt` has 8: 0x10001000 +
    // 0x1000 * n, IRQ 1 + n. The table holds at most
    // MAX_VIRTIO_SLOTS; a tree with more still parses (the extras
    // are ignored — the kernel probes the first slots). A node
    // without a usable `reg` is skipped, not an error: a malformed
    // slot must not fail the whole boot.
    let mut virtio_slots = [(0usize, 0u32); MAX_VIRTIO_SLOTS];
    let mut virtio_count = 0usize;
    for node in fdt.all_nodes() {
        if virtio_count >= MAX_VIRTIO_SLOTS {
            break;
        }
        let Some(compat) = node.compatible() else {
            continue;
        };
        if !compat.all().any(|c| c == "virtio,mmio") {
            continue;
        }
        let Some(region) = node.reg().and_then(|mut regs| regs.next()) else {
            continue;
        };
        let base = region.starting_address as usize;
        let irq = node
            .interrupts()
            .and_then(|mut it| it.next())
            .map(|i| i as u32)
            .unwrap_or(0);
        virtio_slots[virtio_count] = (base, irq);
        virtio_count += 1;
    }
    Ok(DtbInfo {
        ram_base,
        ram_len,
        uart_base,
        plic_base,
        isa,
        isa_len,
        timebase_hz,
        cpu_count,
        virtio_slots,
        virtio_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal FDT emitter for tests: builds a QEMU-`virt`-shaped
    /// tree by hand (header + empty reservation block + structure
    /// block + strings block, all big-endian, 4-byte aligned), so
    /// the parse is driven against real bytes without a QEMU DTB
    /// on disk.
    struct DtbBuilder {
        strukt: Vec<u8>,
        strings: Vec<u8>,
    }

    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_END: u32 = 9;

    fn be32(v: u32) -> [u8; 4] {
        v.to_be_bytes()
    }

    fn be64(v: u64) -> [u8; 8] {
        v.to_be_bytes()
    }

    impl DtbBuilder {
        fn new() -> Self {
            Self {
                strukt: Vec::new(),
                strings: Vec::new(),
            }
        }

        fn intern(&mut self, name: &str) -> u32 {
            // The strings block is a NUL-separated list; reuse an
            // existing entry when the name is already there.
            let mut off = 0usize;
            for part in self.strings.split(|b| *b == 0) {
                if part == name.as_bytes() {
                    return off as u32;
                }
                off += part.len() + 1;
            }
            let at = self.strings.len() as u32;
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);
            at
        }

        fn pad4(buf: &mut Vec<u8>) {
            while !buf.len().is_multiple_of(4) {
                buf.push(0);
            }
        }

        fn begin_node(&mut self, name: &str) {
            self.strukt.extend_from_slice(&be32(FDT_BEGIN_NODE));
            self.strukt.extend_from_slice(name.as_bytes());
            self.strukt.push(0);
            Self::pad4(&mut self.strukt);
        }

        fn end_node(&mut self) {
            self.strukt.extend_from_slice(&be32(FDT_END_NODE));
        }

        fn prop(&mut self, name: &str, value: &[u8]) {
            let nameoff = self.intern(name);
            self.strukt.extend_from_slice(&be32(FDT_PROP));
            self.strukt.extend_from_slice(&be32(value.len() as u32));
            self.strukt.extend_from_slice(&be32(nameoff));
            self.strukt.extend_from_slice(value);
            Self::pad4(&mut self.strukt);
        }

        fn prop_u32(&mut self, name: &str, v: u32) {
            self.prop(name, &be32(v));
        }

        fn prop_str(&mut self, name: &str, value: &str) {
            let mut v = value.as_bytes().to_vec();
            v.push(0);
            self.prop(name, &v);
        }

        fn prop_reg(&mut self, addr: u64, size: u64) {
            let mut v = Vec::new();
            v.extend_from_slice(&be64(addr));
            v.extend_from_slice(&be64(size));
            self.prop("reg", &v);
        }

        /// A QEMU-`virt`-shaped tree: root (`#address-cells` /
        /// `#size-cells` = 2), `/memory@80000000` (512 MiB),
        /// `/soc` with `serial@10000000` (ns16550a),
        /// `plic@c000000` (riscv,plic0), and two `virtio,mmio`
        /// slots (0x10001000 IRQ 1, 0x10002000 IRQ 2),
        /// `/cpus/cpu@0` with the ISA string. `with_plic` / `isa`
        /// let tests vary it. `timebase` is the `/cpus`
        /// `timebase-frequency` in Hz (`None` omits the property —
        /// a tree that never describes its timebase). `with_virtio`
        /// omits the virtio slots (a tree with no disk).
        ///
        /// The `/soc` node carries `#interrupt-cells = 1` so the
        /// virtio nodes' `interrupts` property resolves: on real
        /// QEMU `virt` the virtio nodes name the PLIC as their
        /// `interrupt-parent` (which has `#interrupt-cells = 1`);
        /// the synthetic tree has no phandle, so the parent's
        /// cells stand in (the fdt crate's fallback).
        fn virt_tree(with_plic: bool, isa: &str) -> Vec<u8> {
            Self::virt_tree_tb(with_plic, isa, Some(10_000_000))
        }

        fn virt_tree_tb(with_plic: bool, isa: &str, timebase: Option<u32>) -> Vec<u8> {
            Self::virt_tree_full(with_plic, isa, timebase, true)
        }

        fn virt_tree_full(
            with_plic: bool,
            isa: &str,
            timebase: Option<u32>,
            with_virtio: bool,
        ) -> Vec<u8> {
            Self::virt_tree_full_cpus(with_plic, isa, timebase, with_virtio, 1)
        }

        /// As [`Self::virt_tree_full`], with `cpus` `cpu@N` nodes
        /// (Phase 8: the `-smp N` shape — QEMU `virt` numbers them
        /// `cpu@0`..`cpu@(N-1)` with `reg = N`).
        fn virt_tree_full_cpus(
            with_plic: bool,
            isa: &str,
            timebase: Option<u32>,
            with_virtio: bool,
            cpus: usize,
        ) -> Vec<u8> {
            let mut b = Self::new();
            b.begin_node("");
            b.prop_u32("#address-cells", 2);
            b.prop_u32("#size-cells", 2);
            b.begin_node("memory@80000000");
            b.prop_str("device_type", "memory");
            b.prop_reg(0x8000_0000, 0x2000_0000);
            b.end_node();
            b.begin_node("soc");
            b.prop_u32("#address-cells", 2);
            b.prop_u32("#size-cells", 2);
            b.prop_u32("#interrupt-cells", 1);
            b.begin_node("serial@10000000");
            b.prop_str("compatible", "ns16550a");
            b.prop_reg(0x1000_0000, 0x100);
            b.end_node();
            if with_plic {
                b.begin_node("plic@c000000");
                b.prop_str("compatible", "riscv,plic0");
                b.prop_reg(0x0c00_0000, 0x0400_0000);
                b.end_node();
            }
            if with_virtio {
                b.begin_node("virtio@10001000");
                b.prop_str("compatible", "virtio,mmio");
                b.prop_reg(0x1000_1000, 0x1000);
                b.prop_u32("interrupts", 1);
                b.end_node();
                b.begin_node("virtio@10002000");
                b.prop_str("compatible", "virtio,mmio");
                b.prop_reg(0x1000_2000, 0x1000);
                b.prop_u32("interrupts", 2);
                b.end_node();
            }
            b.end_node(); // soc
            b.begin_node("cpus");
            b.prop_u32("#address-cells", 1);
            b.prop_u32("#size-cells", 0);
            if let Some(hz) = timebase {
                b.prop_u32("timebase-frequency", hz);
            }
            for i in 0..cpus {
                // Node names are static strings (the test tree
                // never has more than 8 cpus — MAX_HARTS on the
                // kernel side).
                let name = [
                    "cpu@0", "cpu@1", "cpu@2", "cpu@3", "cpu@4", "cpu@5", "cpu@6", "cpu@7",
                ][i];
                b.begin_node(name);
                b.prop_str("device_type", "cpu");
                b.prop_str("riscv,isa", isa);
                b.prop_u32("reg", i as u32);
                b.end_node();
            }
            b.end_node(); // cpus
            b.end_node(); // root
            b.finish()
        }

        /// Finish the tree: append FDT_END and wrap the structure
        /// and strings blocks in a header plus an empty reservation
        /// block (40-byte header + 16-byte reservation block).
        fn finish(mut self) -> Vec<u8> {
            self.strukt.extend_from_slice(&be32(FDT_END));
            let off_mem_rsvmap = 40u32;
            let off_dt_struct = off_mem_rsvmap + 16;
            let off_dt_strings = off_dt_struct + self.strukt.len() as u32;
            let totalsize = off_dt_strings + self.strings.len() as u32;
            let mut out = Vec::with_capacity(totalsize as usize);
            out.extend_from_slice(&be32(0xd00dfeed));
            out.extend_from_slice(&be32(totalsize));
            out.extend_from_slice(&be32(off_dt_struct));
            out.extend_from_slice(&be32(off_dt_strings));
            out.extend_from_slice(&be32(off_mem_rsvmap));
            out.extend_from_slice(&be32(17)); // version
            out.extend_from_slice(&be32(16)); // last compatible version
            out.extend_from_slice(&be32(0)); // boot cpuid (physical)
            out.extend_from_slice(&be32(self.strings.len() as u32));
            out.extend_from_slice(&be32(self.strukt.len() as u32));
            // Empty reservation block: one (address, size) = (0, 0)
            // terminator pair.
            out.extend_from_slice(&be64(0));
            out.extend_from_slice(&be64(0));
            out.extend_from_slice(&self.strukt);
            out.extend_from_slice(&self.strings);
            debug_assert_eq!(out.len(), totalsize as usize);
            out
        }
    }

    #[test]
    fn parses_virt_like_dtb() {
        let dtb = DtbBuilder::virt_tree(true, "rv64imafdc_zicsr_zifencei_sstc");
        let info = parse_dtb(&dtb).expect("virt-shaped DTB parses");
        assert_eq!(info.ram_base, 0x8000_0000);
        assert_eq!(info.ram_len, 0x2000_0000);
        assert_eq!(info.uart_base, 0x1000_0000);
        assert_eq!(info.plic_base, Some(0x0c00_0000));
        assert_eq!(info.isa_str(), "rv64imafdc_zicsr_zifencei_sstc");
        assert!(info.has_sstc());
        assert_eq!(info.timebase_hz, Some(10_000_000));
        // One cpu node in the synthetic tree.
        assert_eq!(info.cpu_count, 1);
        // The two virtio-mmio slots, in DTB order.
        assert_eq!(info.virtio_count, 2);
        assert_eq!(info.virtio(), &[(0x1000_1000, 1), (0x1000_2000, 2)]);
    }

    #[test]
    fn cpu_count_counts_the_cpu_nodes() {
        // Phase 8 (SMP): the `-smp 4` shape — four cpu nodes, and
        // the ISA string still comes from the first one.
        let dtb = DtbBuilder::virt_tree_full_cpus(
            true,
            "rv64imafdc_zicsr_zifencei_sstc",
            Some(10_000_000),
            true,
            4,
        );
        let info = parse_dtb(&dtb).expect("parses with four cpus");
        assert_eq!(info.cpu_count, 4);
        assert_eq!(info.isa_str(), "rv64imafdc_zicsr_zifencei_sstc");
        assert!(info.has_sstc());
        // And the one-cpu tree still counts 1.
        let dtb = DtbBuilder::virt_tree(true, "rv64imafdc");
        let info = parse_dtb(&dtb).expect("parses with one cpu");
        assert_eq!(info.cpu_count, 1);
    }

    #[test]
    fn timebase_frequency_is_optional() {
        // A tree with no `timebase-frequency` property: the parse
        // still succeeds, and the kernel assumes 10 MHz (Phase 2).
        let dtb = DtbBuilder::virt_tree_tb(true, "rv64imafdc_zicsr_zifencei_sstc", None);
        let info = parse_dtb(&dtb).expect("parses without a timebase");
        assert_eq!(info.timebase_hz, None);
        // And a non-10 MHz timebase is read verbatim, not normalised.
        let dtb = DtbBuilder::virt_tree_tb(true, "rv64imafdc", Some(25_000_000));
        let info = parse_dtb(&dtb).expect("parses with a 25 MHz timebase");
        assert_eq!(info.timebase_hz, Some(25_000_000));
    }

    #[test]
    fn isa_without_sstc() {
        let dtb = DtbBuilder::virt_tree(true, "rv64imafdc_zicsr_zifencei");
        let info = parse_dtb(&dtb).expect("parses");
        assert_eq!(info.isa_str(), "rv64imafdc_zicsr_zifencei");
        assert!(!info.has_sstc());
    }

    #[test]
    fn plic_is_optional() {
        let dtb = DtbBuilder::virt_tree(false, "rv64imafdc");
        let info = parse_dtb(&dtb).expect("parses without a PLIC node");
        assert_eq!(info.plic_base, None);
        assert_eq!(info.uart_base, 0x1000_0000);
    }

    #[test]
    fn missing_memory_node() {
        // A tree with no /memory node at all.
        let mut b = DtbBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.begin_node("soc");
        b.begin_node("serial@10000000");
        b.prop_str("compatible", "ns16550a");
        b.prop_reg(0x1000_0000, 0x100);
        b.end_node();
        b.end_node();
        b.end_node();
        let out = b.finish();
        assert_eq!(parse_dtb(&out), Err(DtbError::NoMemoryNode));
    }

    #[test]
    fn missing_uart_node() {
        // Memory present, no ns16550a node.
        let mut b = DtbBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.begin_node("memory@80000000");
        b.prop_reg(0x8000_0000, 0x2000_0000);
        b.end_node();
        b.end_node();
        let out = b.finish();
        assert_eq!(parse_dtb(&out), Err(DtbError::NoUartNode));
    }

    #[test]
    fn no_virtio_nodes_is_not_an_error() {
        // A tree with no virtio nodes at all: the parse still
        // succeeds, with an empty slot table (the kernel then has
        // no disk; Phase 5's mount reports it).
        let dtb = DtbBuilder::virt_tree_full(true, "rv64imafdc", Some(10_000_000), false);
        let info = parse_dtb(&dtb).expect("parses without virtio nodes");
        assert_eq!(info.virtio_count, 0);
        assert_eq!(info.virtio(), &[]);
    }

    #[test]
    fn virtio_node_without_reg_is_skipped() {
        // One malformed virtio node (no `reg`) followed by a good
        // one: the malformed slot is skipped, the good one is
        // recorded, and the parse still succeeds — a bad slot must
        // not fail the whole boot.
        let mut b = DtbBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.begin_node("memory@80000000");
        b.prop_reg(0x8000_0000, 0x2000_0000);
        b.end_node();
        b.begin_node("soc");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.prop_u32("#interrupt-cells", 1);
        b.begin_node("serial@10000000");
        b.prop_str("compatible", "ns16550a");
        b.prop_reg(0x1000_0000, 0x100);
        b.end_node();
        b.begin_node("virtio@10001000");
        b.prop_str("compatible", "virtio,mmio");
        b.prop_u32("interrupts", 1);
        b.end_node();
        b.begin_node("virtio@10002000");
        b.prop_str("compatible", "virtio,mmio");
        b.prop_reg(0x1000_2000, 0x1000);
        b.prop_u32("interrupts", 2);
        b.end_node();
        b.end_node(); // soc
        b.begin_node("cpus");
        b.begin_node("cpu@0");
        b.prop_str("riscv,isa", "rv64imafdc");
        b.end_node();
        b.end_node(); // cpus
        b.end_node(); // root
        let dtb = b.finish();
        let info = parse_dtb(&dtb).expect("parses with a reg-less virtio node");
        assert_eq!(info.virtio_count, 1);
        assert_eq!(info.virtio(), &[(0x1000_2000, 2)]);
    }

    #[test]
    fn bad_magic_and_short_buffer() {
        let mut dtb = DtbBuilder::virt_tree(true, "rv64imafdc");
        dtb[0] = 0x00; // corrupt the magic
        assert_eq!(parse_dtb(&dtb), Err(DtbError::BadMagic));
        let dtb = DtbBuilder::virt_tree(true, "rv64imafdc");
        assert_eq!(parse_dtb(&dtb[..10]), Err(DtbError::TooSmall));
        assert_eq!(parse_dtb(&[]), Err(DtbError::TooSmall));
    }

    #[test]
    fn long_isa_truncates_without_panicking() {
        let long = "rv64imafdc_".to_string() + &"zext_".repeat(20);
        assert!(long.len() > 64);
        let dtb = DtbBuilder::virt_tree(true, &long);
        let info = parse_dtb(&dtb).expect("parses");
        assert_eq!(info.isa_len, 64);
        assert_eq!(info.isa_str().len(), 64);
    }
}
