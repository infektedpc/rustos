//! 3-level Sv39 paging (RISC-V, Phase 2 of the RISC-V port).
//!
//! The riscv equivalent of [`crate::paging`] (the x86 4-level
//! walker): same function shapes (`map` / `translate` / `unmap`),
//! different constants. Sv39 is a 3-level tree over 39-bit virtual
//! addresses: VPN[2] = bits 38:30, VPN[1] = bits 29:21, VPN[0] =
//! bits 20:12, offset = bits 11:0; 512 entries per 4 KiB table; a
//! PTE with R=1 or X=1 is a leaf (4 KiB at level 0, a 2 MiB
//! megapage at level 1, a 1 GiB gigapage at level 2), R=W=X=0 is a
//! pointer to the next level. `satp` MODE 8 selects Sv39 (see the
//! kernel's `arch::riscv64::mmu`).
//!
//! Model: page tables live in memory and are addressed by physical
//! address. On the kernel the tables are identity-mapped, so a
//! physical address can be dereferenced as a pointer; the host
//! tests use the same identity assumption with aligned boxed
//! tables. Intermediate tables are NOT allocated here — the caller
//! supplies an allocator (`FnMut() -> Option<*mut Sv39Table>`),
//! because the kernel's tables must come from a static, 4 KiB
//! aligned pool (the heap cannot guarantee 4 KiB alignment), while
//! a host test can hand out boxed tables. A table the allocator
//! returns must be zeroed and stay alive as long as the mapping
//! does; the mapper never frees one.

use crate::addr::{PhysAddr, VirtAddr, PAGE_SIZE};

/// PTE bit 0: valid.
pub const SV39_PTE_V: u64 = 1 << 0;
/// PTE bit 1: readable.
pub const SV39_PTE_R: u64 = 1 << 1;
/// PTE bit 2: writable.
pub const SV39_PTE_W: u64 = 1 << 2;
/// PTE bit 3: executable.
pub const SV39_PTE_X: u64 = 1 << 3;
/// PTE bit 4: accessible from userspace.
pub const SV39_PTE_U: u64 = 1 << 4;
/// PTE bit 5: global (not flushed on a one-address-space TLB flush).
pub const SV39_PTE_G: u64 = 1 << 5;
/// PTE bit 6: accessed.
pub const SV39_PTE_A: u64 = 1 << 6;
/// PTE bit 7: dirty.
pub const SV39_PTE_D: u64 = 1 << 7;

/// PTE bits 53:10 hold the physical page number.
pub const SV39_PTE_PPN_MASK: u64 = 0x003f_ffff_ffff_fc00;

/// Entries per Sv39 page table.
pub const SV39_ENTRY_COUNT: usize = 512;

/// One 4 KiB page table: 512 entries. Must be 4 KiB aligned in
/// memory (the PPN in a PTE points at it) — the kernel keeps its
/// tables in `#[repr(align(4096))]` statics, the tests in aligned
/// boxes.
pub type Sv39Table = [u64; 512];

/// True when `va` is a canonical Sv39 address: bits 63:39 must all
/// equal bit 38 (all zero for the low half, all one for the high
/// half). A non-canonical address faults in hardware no matter what
/// the tables say, so the mapper refuses it outright.
pub const fn is_canonical(va: usize) -> bool {
    let low = va & ((1usize << 39) - 1);
    va == low || va == low | (usize::MAX << 39)
}

/// The 9-bit VPN slice for `level` (2, 1, or 0).
pub const fn vpn(va: usize, level: u32) -> usize {
    (va >> (12 + 9 * level)) & 0x1ff
}

/// The `satp` value for an Sv39 root table at `root_pa`: MODE 8
/// (Sv39) in bits 63:60, the root's physical page number in
/// bits 43:0. ASID 0 — RustOS does no ASID tagging, so every
/// `satp` switch fences the whole TLB (the kernel's `load_satp`
/// pairs the write with `sfence.vma`).
///
/// Phase 9: each userspace task gets its own root, so this is
/// what the switch path writes when it loads a task — the kernel
/// root for a kernel task, the task's own root for a user task.
pub const fn satp_sv39(root_pa: usize) -> usize {
    (8usize << 60) | (root_pa >> 12)
}

/// The root table's physical address back out of a `satp` value:
/// the inverse of [`satp_sv39`] (the MODE bits are dropped). The
/// loader uses it to restore the previously-loaded table after
/// its temporary switch into a new task's root.
pub const fn satp_root_pa(satp: usize) -> usize {
    (satp & ((1usize << 44) - 1)) << 12
}

/// Build a PTE from a physical address + flag bits (V is always
/// set). `pa` must be aligned to the page size the leaf will cover
/// (4 KiB, 2 MiB, or 1 GiB); the low bits are dropped, not checked.
pub const fn pte_new(pa: usize, flags: u64) -> u64 {
    (((pa >> 12) as u64) << 10) | (flags & 0x3ff) | SV39_PTE_V
}

/// True when the PTE is valid (present).
pub const fn pte_is_valid(pte: u64) -> bool {
    pte & SV39_PTE_V != 0
}

/// True when the PTE is a leaf: R=1 or X=1. A valid non-leaf (R=W=X=0)
/// is a pointer to the next level.
pub const fn pte_is_leaf(pte: u64) -> bool {
    pte & (SV39_PTE_R | SV39_PTE_X) != 0
}

/// The physical address a PTE points at (page-aligned; for a leaf
/// this is the base of the page / megapage / gigapage).
pub const fn pte_pa(pte: u64) -> usize {
    (((pte & SV39_PTE_PPN_MASK) >> 10) << 12) as usize
}

/// Why an Sv39 map/unmap failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sv39MapError {
    /// The page is already mapped.
    AlreadyMapped,
    /// The virtual or physical address is not aligned to the page
    /// size (4 KiB for `map`, 2 MiB for `map_megapage`).
    InvalidAddress,
    /// The page is not mapped.
    NotMapped,
    /// The table allocator ran out of tables.
    OutOfTables,
    /// The virtual address is not a canonical Sv39 address.
    NotCanonical,
}

/// Software page-table walker / mapper over a 3-level Sv39 tree.
pub struct Sv39Mapper {
    root: *mut Sv39Table,
}

impl Sv39Mapper {
    /// Build a mapper over a root table the caller owns (a static
    /// on the kernel, an aligned box in tests). The root must be
    /// zeroed.
    pub fn from_root(root: *mut Sv39Table) -> Self {
        Self { root }
    }

    /// The root table's address (its physical address on the kernel,
    /// where the tables are identity-mapped — what goes into `satp`).
    pub fn root_addr(&self) -> PhysAddr {
        PhysAddr::new(self.root as u64)
    }

    fn table_at(pa: usize) -> *mut Sv39Table {
        pa as *mut Sv39Table
    }

    /// Walk to the table that holds the leaf for `va`, allocating
    /// intermediate tables as needed. `leaf_level` is 0 (4 KiB
    /// pages) or 1 (2 MiB megapages). Returns the leaf table + index.
    unsafe fn walk_alloc(
        &mut self,
        va: usize,
        leaf_level: u32,
        alloc_table: &mut dyn FnMut() -> Option<*mut Sv39Table>,
    ) -> Result<(*mut Sv39Table, usize), Sv39MapError> {
        let mut table = self.root;
        let mut level = 2u32;
        while level > leaf_level {
            let idx = vpn(va, level);
            let entry = unsafe { &mut (*table)[idx] };
            if !pte_is_valid(*entry) {
                let new_table = alloc_table().ok_or(Sv39MapError::OutOfTables)?;
                unsafe { core::ptr::write_bytes(new_table, 0, 1) };
                *entry = pte_new(new_table as usize, 0);
            }
            if pte_is_leaf(*entry) {
                // A leaf where a pointer should be: the range is
                // already covered by a larger page.
                return Err(Sv39MapError::AlreadyMapped);
            }
            table = Self::table_at(pte_pa(*entry));
            level -= 1;
        }
        Ok((table, vpn(va, leaf_level)))
    }

    /// Map one 4 KiB page: `virt` -> `phys` with `flags` (one of
    /// the `SV39_PTE_*` bits; V is always set). Both addresses must
    /// be 4 KiB aligned; `virt` must be canonical. Fails if already
    /// mapped (at any page size) or the table allocator runs out.
    pub fn map(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: u64,
        alloc_table: &mut dyn FnMut() -> Option<*mut Sv39Table>,
    ) -> Result<(), Sv39MapError> {
        let va = virt.as_usize();
        let pa = phys.as_usize();
        if !is_canonical(va) {
            return Err(Sv39MapError::NotCanonical);
        }
        if !va.is_multiple_of(PAGE_SIZE) || !pa.is_multiple_of(PAGE_SIZE) {
            return Err(Sv39MapError::InvalidAddress);
        }
        let (table, idx) = unsafe { self.walk_alloc(va, 0, alloc_table) }?;
        let leaf = unsafe { &mut (*table)[idx] };
        if pte_is_valid(*leaf) {
            return Err(Sv39MapError::AlreadyMapped);
        }
        *leaf = pte_new(pa, flags);
        Ok(())
    }

    /// Map one 2 MiB megapage: `virt` -> `phys` with `flags`. Both
    /// addresses must be 2 MiB aligned; `virt` must be canonical.
    /// Fails if any 4 KiB page inside is already mapped, or the
    /// table allocator runs out.
    pub fn map_megapage(
        &mut self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: u64,
        alloc_table: &mut dyn FnMut() -> Option<*mut Sv39Table>,
    ) -> Result<(), Sv39MapError> {
        let va = virt.as_usize();
        let pa = phys.as_usize();
        if !is_canonical(va) {
            return Err(Sv39MapError::NotCanonical);
        }
        if !va.is_multiple_of(2 * 1024 * 1024) || !pa.is_multiple_of(2 * 1024 * 1024) {
            return Err(Sv39MapError::InvalidAddress);
        }
        let (table, idx) = unsafe { self.walk_alloc(va, 1, alloc_table) }?;
        let leaf = unsafe { &mut (*table)[idx] };
        if pte_is_valid(*leaf) {
            return Err(Sv39MapError::AlreadyMapped);
        }
        *leaf = pte_new(pa, flags);
        Ok(())
    }

    /// Translate a virtual address, or `None` if any level is
    /// unmapped, the address is non-canonical, or a leaf is missing.
    /// The offset within the page / megapage / gigapage is preserved.
    pub fn translate(&self, virt: VirtAddr) -> Option<PhysAddr> {
        let va = virt.as_usize();
        if !is_canonical(va) {
            return None;
        }
        let mut table = self.root;
        let mut level = 2u32;
        loop {
            let idx = vpn(va, level);
            let entry = unsafe { (*table)[idx] };
            if !pte_is_valid(entry) {
                return None;
            }
            if pte_is_leaf(entry) {
                let page_size = 1usize << (12 + 9 * level);
                let offset = va & (page_size - 1);
                return Some(PhysAddr::new((pte_pa(entry) + offset) as u64));
            }
            if level == 0 {
                return None;
            }
            table = Self::table_at(pte_pa(entry));
            level -= 1;
        }
    }

    /// Unmap one 4 KiB page, returning its old physical frame
    /// address. Unmapping a megapage-covered address fails with
    /// `NotMapped` (use the megapage's own unmap) — a 4 KiB unmap
    /// must not silently split a larger leaf.
    pub fn unmap(&mut self, virt: VirtAddr) -> Result<PhysAddr, Sv39MapError> {
        let va = virt.as_usize();
        if !is_canonical(va) {
            return Err(Sv39MapError::NotCanonical);
        }
        if !va.is_multiple_of(PAGE_SIZE) {
            return Err(Sv39MapError::InvalidAddress);
        }
        let mut table = self.root;
        let mut level = 2u32;
        while level > 0 {
            let idx = vpn(va, level);
            let entry = unsafe { (*table)[idx] };
            if !pte_is_valid(entry) {
                return Err(Sv39MapError::NotMapped);
            }
            if pte_is_leaf(entry) {
                return Err(Sv39MapError::NotMapped);
            }
            table = Self::table_at(pte_pa(entry));
            level -= 1;
        }
        let leaf = unsafe { &mut (*table)[vpn(va, 0)] };
        if !pte_is_valid(*leaf) {
            return Err(Sv39MapError::NotMapped);
        }
        let old = pte_pa(*leaf);
        *leaf = 0;
        Ok(PhysAddr::new(old as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    /// A 4 KiB-aligned page-table page, for the test allocator.
    #[repr(align(4096))]
    struct AlignedTable(Sv39Table);

    /// Test table pool: hands out zeroed, aligned tables one by one.
    struct Pool {
        tables: Vec<*mut Sv39Table>,
        next: usize,
    }

    impl Pool {
        fn new(n: usize) -> Self {
            let mut tables = Vec::new();
            for _ in 0..n {
                let t = Box::leak(Box::new(AlignedTable([0; 512])));
                tables.push(&mut t.0 as *mut Sv39Table);
            }
            Self { tables, next: 0 }
        }

        fn alloc(&mut self) -> Option<*mut Sv39Table> {
            let t = *self.tables.get(self.next)?;
            self.next += 1;
            Some(t)
        }
    }

    fn mapper_with_pool(n: usize) -> (Sv39Mapper, Pool, &'static mut AlignedTable) {
        let root = Box::leak(Box::new(AlignedTable([0; 512])));
        (
            Sv39Mapper::from_root(&mut root.0 as *mut Sv39Table),
            Pool::new(n),
            root,
        )
    }

    #[test]
    fn pte_round_trip() {
        let pte = pte_new(0x8000_0000, SV39_PTE_R | SV39_PTE_W);
        assert!(pte_is_valid(pte));
        assert!(pte_is_leaf(pte));
        assert_eq!(pte_pa(pte), 0x8000_0000);
        // Flag bits must not leak into the address.
        assert_eq!(pte_pa(pte) & 0xfff, 0);
        // A pointer entry (V only) is not a leaf.
        let ptr = pte_new(0x8020_0000, 0);
        assert!(pte_is_valid(ptr));
        assert!(!pte_is_leaf(ptr));
        assert_eq!(pte_pa(ptr), 0x8020_0000);
    }

    #[test]
    fn vpn_slices_split_the_address() {
        // 0x8020_1000: VPN[2]=2, VPN[1]=1, VPN[0]=1.
        assert_eq!(vpn(0x8020_1000, 2), 2);
        assert_eq!(vpn(0x8020_1000, 1), 1);
        assert_eq!(vpn(0x8020_1000, 0), 1);
        // 0x1000_0000 (UART0): VPN[2]=0, VPN[1]=128, VPN[0]=0.
        assert_eq!(vpn(0x1000_0000, 2), 0);
        assert_eq!(vpn(0x1000_0000, 1), 128);
        assert_eq!(vpn(0x1000_0000, 0), 0);
    }

    #[test]
    fn canonical_addresses() {
        assert!(is_canonical(0x0));
        assert!(is_canonical(0x8020_0000));
        assert!(is_canonical((1usize << 39) - 1));
        assert!(is_canonical(usize::MAX));
        assert!(is_canonical(usize::MAX - (1usize << 39) + 1));
        assert!(!is_canonical(1usize << 39));
        assert!(!is_canonical(0x0000_0100_0000_0000));
    }

    #[test]
    fn map_translate_unmap_4k() {
        let (mut m, mut pool, _root) = mapper_with_pool(4);
        let v = VirtAddr::new(0x400000);
        let p = PhysAddr::new(0x100000);
        assert_eq!(m.translate(v), None);
        m.map(v, p, SV39_PTE_R | SV39_PTE_W, &mut || pool.alloc())
            .unwrap();
        assert_eq!(m.translate(v), Some(p));
        // Offset within the page is preserved.
        assert_eq!(
            m.translate(VirtAddr::new(0x400abc)),
            Some(PhysAddr::new(0x100abc))
        );
        assert_eq!(
            m.map(v, p, SV39_PTE_R, &mut || pool.alloc()),
            Err(Sv39MapError::AlreadyMapped)
        );
        assert_eq!(m.unmap(v).unwrap(), p);
        assert_eq!(m.translate(v), None);
        assert_eq!(m.unmap(v), Err(Sv39MapError::NotMapped));
    }

    #[test]
    fn map_rejects_unaligned_and_noncanonical() {
        let (mut m, mut pool, _root) = mapper_with_pool(4);
        assert_eq!(
            m.map(
                VirtAddr::new(0x400001),
                PhysAddr::new(0x100000),
                SV39_PTE_R,
                &mut || pool.alloc()
            ),
            Err(Sv39MapError::InvalidAddress)
        );
        assert_eq!(
            m.map(
                VirtAddr::new(0x400000),
                PhysAddr::new(0x100001),
                SV39_PTE_R,
                &mut || pool.alloc()
            ),
            Err(Sv39MapError::InvalidAddress)
        );
        assert_eq!(
            m.map(
                VirtAddr::new(1u64 << 39),
                PhysAddr::new(0x100000),
                SV39_PTE_R,
                &mut || pool.alloc()
            ),
            Err(Sv39MapError::NotCanonical)
        );
        assert_eq!(m.translate(VirtAddr::new(1u64 << 39)), None);
    }

    #[test]
    fn megapage_map_translate() {
        let (mut m, mut pool, _root) = mapper_with_pool(4);
        let v = VirtAddr::new(0x8020_0000);
        let p = PhysAddr::new(0x8020_0000);
        m.map_megapage(v, p, SV39_PTE_R | SV39_PTE_W | SV39_PTE_X, &mut || {
            pool.alloc()
        })
        .unwrap();
        // The base translates, and so does an address 1 MiB in
        // (the offset inside the 2 MiB page is preserved).
        assert_eq!(m.translate(v), Some(p));
        assert_eq!(
            m.translate(VirtAddr::new(0x8030_0000)),
            Some(PhysAddr::new(0x8030_0000))
        );
        assert_eq!(
            m.translate(VirtAddr::new(0x803f_fffc)),
            Some(PhysAddr::new(0x803f_fffc))
        );
        // Just past the megapage is unmapped.
        assert_eq!(m.translate(VirtAddr::new(0x8040_0000)), None);
        // A 4 KiB map inside the megapage fails: the range is covered.
        assert_eq!(
            m.map(
                VirtAddr::new(0x8020_1000),
                PhysAddr::new(0x9000),
                SV39_PTE_R,
                &mut || pool.alloc()
            ),
            Err(Sv39MapError::AlreadyMapped)
        );
        // A second megapage at the same address fails too.
        assert_eq!(
            m.map_megapage(v, p, SV39_PTE_R, &mut || pool.alloc()),
            Err(Sv39MapError::AlreadyMapped)
        );
        // Unaligned megapages are rejected.
        assert_eq!(
            m.map_megapage(
                VirtAddr::new(0x8040_1000),
                PhysAddr::new(0x8040_1000),
                SV39_PTE_R,
                &mut || pool.alloc()
            ),
            Err(Sv39MapError::InvalidAddress)
        );
    }

    #[test]
    fn identity_map_shape_of_phase_2() {
        // The Phase 2 kernel identity map, built the way the
        // kernel builds it: root[0] -> one L1 table with 512
        // megapages covering the low 1 GiB (devices), root[2] ->
        // one L1 table with 256 megapages covering 512 MiB of RAM.
        let (mut m, mut pool, _root) = mapper_with_pool(4);
        let dev = SV39_PTE_R | SV39_PTE_W | SV39_PTE_G | SV39_PTE_A | SV39_PTE_D;
        let ram = SV39_PTE_R | SV39_PTE_W | SV39_PTE_X | SV39_PTE_G | SV39_PTE_A | SV39_PTE_D;
        for i in 0..512usize {
            let base = i * 2 * 1024 * 1024;
            m.map_megapage(
                VirtAddr::new(base as u64),
                PhysAddr::new(base as u64),
                dev,
                &mut || pool.alloc(),
            )
            .unwrap();
        }
        for i in 0..256usize {
            let base = 0x8000_0000 + i * 2 * 1024 * 1024;
            m.map_megapage(
                VirtAddr::new(base as u64),
                PhysAddr::new(base as u64),
                ram,
                &mut || pool.alloc(),
            )
            .unwrap();
        }
        // Only two intermediate tables were needed (one per L1).
        assert_eq!(pool.next, 2);
        // The kernel, the UART, the PLIC, and the CLINT all
        // translate identity.
        assert_eq!(
            m.translate(VirtAddr::new(0x8020_0000)),
            Some(PhysAddr::new(0x8020_0000))
        );
        assert_eq!(
            m.translate(VirtAddr::new(0x1000_0000)),
            Some(PhysAddr::new(0x1000_0000))
        );
        assert_eq!(
            m.translate(VirtAddr::new(0x0c00_0000)),
            Some(PhysAddr::new(0x0c00_0000))
        );
        assert_eq!(
            m.translate(VirtAddr::new(0x0200_0000)),
            Some(PhysAddr::new(0x0200_0000))
        );
        assert_eq!(
            m.translate(VirtAddr::new(0x9fff_f000)),
            Some(PhysAddr::new(0x9fff_f000))
        );
        // Between the devices and RAM (VPN[2]=1), and past RAM, is
        // unmapped — a fault there is a real fault, not a silent
        // wrong translation.
        assert_eq!(m.translate(VirtAddr::new(0x4000_0000)), None);
        assert_eq!(m.translate(VirtAddr::new(0xa000_0000)), None);
        assert_eq!(m.translate(VirtAddr::new(0xc000_0000)), None);
    }

    #[test]
    fn out_of_tables_surfaces() {
        let (mut m, mut pool, _root) = mapper_with_pool(0);
        assert_eq!(
            m.map(
                VirtAddr::new(0x400000),
                PhysAddr::new(0x100000),
                SV39_PTE_R,
                &mut || pool.alloc()
            ),
            Err(Sv39MapError::OutOfTables)
        );
    }

    #[test]
    fn satp_value_encoding() {
        // MODE 8 (Sv39) in bits 63:60, the root PPN in bits 43:0,
        // ASID 0. The kernel root at 0x80201000 (a 4 KiB aligned
        // table in the kernel image) encodes to exactly this.
        assert_eq!(satp_sv39(0x8020_1000), (8usize << 60) | 0x80201);
        assert_eq!(satp_sv39(0x8000_0000), (8usize << 60) | 0x80000);
        // The inverse: the root address comes back out of the value.
        assert_eq!(
            satp_root_pa(satp_sv39(0x8020_1000)),
            0x8020_1000
        );
        assert_eq!(satp_root_pa(satp_sv39(0x8300_0000)), 0x8300_0000);
        // The MODE bits do not leak into the address.
        assert_eq!(satp_root_pa((8usize << 60) | 0x80201), 0x8020_1000);
    }

    #[test]
    fn per_task_roots_isolate_user_pages() {
        // The Phase 9 shape, at the walker level: two per-task
        // roots over one shared kernel map. Each root maps the
        // kernel megapage (supervisor-only, no U) plus ONLY its
        // own task's user page — the way the kernel builds a root
        // in `create_user_root` + the loader. A translate through
        // task A's root must never resolve task B's page, and vice
        // versa: that is the fault that kills only the faulting
        // task on the box.
        let kernel_flags = SV39_PTE_R | SV39_PTE_W | SV39_PTE_X | SV39_PTE_G | SV39_PTE_A | SV39_PTE_D;
        let user_flags = SV39_PTE_R | SV39_PTE_W | SV39_PTE_U | SV39_PTE_A | SV39_PTE_D;
        // Task A's root: kernel megapage + A's page at 0x83000000.
        let (mut a, mut pool_a, _root_a) = mapper_with_pool(8);
        a.map_megapage(
            VirtAddr::new(0x8020_0000),
            PhysAddr::new(0x8020_0000),
            kernel_flags,
            &mut || pool_a.alloc(),
        )
        .unwrap();
        a.map(
            VirtAddr::new(0x8300_0000),
            PhysAddr::new(0x8300_0000),
            user_flags,
            &mut || pool_a.alloc(),
        )
        .unwrap();
        // Task B's root: the same kernel megapage + B's page at
        // 0x84000000 — and nothing at A's address.
        let (mut b, mut pool_b, _root_b) = mapper_with_pool(8);
        b.map_megapage(
            VirtAddr::new(0x8020_0000),
            PhysAddr::new(0x8020_0000),
            kernel_flags,
            &mut || pool_b.alloc(),
        )
        .unwrap();
        b.map(
            VirtAddr::new(0x8400_0000),
            PhysAddr::new(0x8400_0000),
            user_flags,
            &mut || pool_b.alloc(),
        )
        .unwrap();
        // Each task sees the kernel and its own page...
        assert_eq!(
            a.translate(VirtAddr::new(0x8020_1000)),
            Some(PhysAddr::new(0x8020_1000))
        );
        assert_eq!(
            b.translate(VirtAddr::new(0x8020_1000)),
            Some(PhysAddr::new(0x8020_1000))
        );
        assert_eq!(
            a.translate(VirtAddr::new(0x8300_0000)),
            Some(PhysAddr::new(0x8300_0000))
        );
        assert_eq!(
            b.translate(VirtAddr::new(0x8400_0000)),
            Some(PhysAddr::new(0x8400_0000))
        );
        // ...and neither sees the other's page at all: a load
        // there faults (page fault, cause 13) instead of
        // translating to the other task's memory — the isolation
        // the shared table never had.
        assert_eq!(a.translate(VirtAddr::new(0x8400_0000)), None);
        assert_eq!(b.translate(VirtAddr::new(0x8300_0000)), None);
        // The leaf flags carry the other half of the isolation:
        // the kernel megapage has no U bit in A's root (a U-mode
        // access faults even though the address translates for
        // S-mode), and A's user page has it. Read the leaves out
        // of A's tables directly: root[2] -> L1, L1[1] is the
        // kernel megapage (0x80200000: VPN[1] = 1), L1[24] ->
        // L0, L0[0] is A's page (0x83000000: VPN[1] = 24,
        // VPN[0] = 0).
        let l1_a = pte_pa(_root_a.0[2]) as *const Sv39Table;
        let kernel_leaf = unsafe { (*l1_a)[1] };
        assert_eq!(kernel_leaf & SV39_PTE_U, 0, "kernel page must not be user");
        let l0_a = pte_pa(unsafe { (*l1_a)[24] }) as *const Sv39Table;
        let user_leaf = unsafe { (*l0_a)[0] };
        assert_ne!(user_leaf & SV39_PTE_U, 0, "user page must be user");
        assert_ne!(user_leaf & SV39_PTE_R, 0);
    }
}
