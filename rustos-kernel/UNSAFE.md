# Unsafe code in `rustos-kernel`

`unsafe` is a waiver: it tells the compiler to stop checking and
trust the programmer. A kernel cannot avoid it — hardware
registers, page tables, context switches, and entry assembly are
not expressible in safe Rust — but it can be concentrated so the
places that need auditing are few, named, and reviewable. That is
what this crate does.

## Where it lives

All raw operations in the library live in the audited layer:

- `src/audited/mod.rs` — shared operations: 32-bit MMIO register
  blocks, byte/dword MMIO, validated syscall buffers, the
  bootloader ramdisk slice, device framebuffers, ELF segment
  copy/BSS zeroing, the `StartInfo` stack write, zeroed task
  buffers, task-stack preparation, and scheduler context
  switching.
- `src/audited/riscv64.rs` — riscv64 operations: CSR access, SBI
  calls, entry-symbol addresses, trap-frame access, DTB slices,
  linker-symbol heap bounds, the Sv39 identity/user table
  statics, and the riscv ABI entry symbols.
- `src/audited/x86_64.rs` — x86_64 operations: offset page-table
  construction and mutation, heap initialisation, the boot frame
  allocator, GDT/TSS/IDT installation, APIC/serial/VGA device
  construction, AHCI DMA frames, the `syscall` GS state and MSRs,
  the vector-0x80 and fast-syscall entry stubs, `int 0x80`, test
  heap/stub helpers, and the x86 ABI entry symbols.

The binary crate has one additional audited module:
`src/riscv_entry.rs`. Its `_start`, `BOOT_STARTED`, trap-entry,
and user-entry assembly must live in the binary crate so the
linker definitely pulls those objects into the final ELF; the
same assembly in the library could sit in an unreferenced codegen
unit and silently never boot.

Everything else in the crate — arch policy, drivers, the syscall
dispatcher, the filesystem, `main.rs` — calls domain-named safe
wrappers from the audited layer and contains no raw operations.

## Enforcement

Both crate roots deny raw operations:

```rust
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
```

`deny`, not `forbid`: `forbid` cannot be overridden by an inner
`allow`, so the audited layer could not exist under it. The only
scoped allows are:

- `#[allow(unsafe_code)] pub(crate) mod audited;` in `src/lib.rs`
- `#[allow(unsafe_code)] mod riscv_entry;` in `src/main.rs`
  (riscv64 only)

Adding `unsafe` anywhere else fails the build. `global_asm!` and
`#[unsafe(no_mangle)]` are caught by the same lint on the pinned
nightly, which is why the entry stubs and ABI symbols live in the
audited layer too. Edition-2021 `static mut` declarations and
plain `extern` blocks are not fully gated by the lint, so they
are kept in the audited layer by construction and should be
grep-checked in review:

```sh
grep -RIn 'global_asm!\|static mut\|no_mangle' rustos-kernel/src
```

Every remaining `unsafe` block, implementation, extern block,
`global_asm!`, and `#[unsafe(no_mangle)]` carries a nearby
`// SAFETY:` comment stating the invariant that makes it sound.

## Rules for adding more

1. Add a wrapper to the audited layer, named for the kernel
   object and its provenance (for example, a DTB virtio slot, a
   just-mapped MMIO page, a validated user buffer, a
   scheduler-owned task stack) — not a generic raw-pointer
   helper.
2. Keep the wrapper as small as the operation it audits. Policy,
   parsing, scheduling decisions, and error handling stay
   outside.
3. State the invariant in a `// SAFETY:` comment at the raw
   operation. If the invariant cannot be stated, that is a
   design finding to report, not a comment to fudge.
4. Do not add an `allow(unsafe_code)` anywhere else. If an
   operation cannot be expressed in the audited layer, report
   why instead of scattering another exception.
5. Preserve exact semantics when moving code: same instructions,
   constants, ordering, symbols, and panic behaviour. A wrapper
   that needs a new panic path or a different access sequence is
   a deliberate change and must be called out as one.

## Honest limits

- This is kernel-crate enforcement, not whole-system
  enforcement. Sibling crates (`rustos-scheduler`,
  `rustos-storage`, `rustos-memory`, and others) still contain
  their own `unsafe`, and the audited wrappers call some of
  those unsafe APIs (context switch, stack preparation). The
  audited layer is the kernel's trusted computing base, not a
  proof about the whole tree.
- Safe wrappers still rely on caller-established provenance:
  the wrapper name and documentation state what the caller must
  have established (a mapped page, a validated buffer, the boot
  contract), and call sites are responsible for it. Concentration
  makes that obligation auditable; it does not make arbitrary
  misuse impossible.
- Boot-only wrappers such as `memory::init`,
  `BootInfoFrameAllocator::init`, and
  `fs::install_bootloader_ramdisk` encode their contract in
  name and documentation rather than in the type system, so
  `main.rs` can stay free of raw operations.
- The kernel cannot be boot-tested in the sandbox. Behaviour
  preservation is by construction (verbatim assembly, same call
  order and constants) plus the host test gate and both arch
  builds — not by an on-box boot.

## Inventory

Before the split: 171 `unsafe` mentions across 27 files in
`rustos-kernel/src`, plus 6 `global_asm!` blocks (2 x86 entry
stubs, 4 riscv entry blocks).

After the split: 94 `unsafe` mentions across 5 files — 92 in the
three audited files (80 blocks, 4 implementations, 1 extern
block, 5 `#[unsafe(no_mangle)]` ABI symbols, 2 explanatory
comments) and 2 explanatory comments in `src/lib.rs` /
`src/main.rs`. No `unsafe` code remains outside the audited
layer and the binary crate's riscv entry module. The 6
`global_asm!` blocks now sit in `src/audited/x86_64.rs` (2) and
`src/riscv_entry.rs` (4), each with a `SAFETY:` comment.
