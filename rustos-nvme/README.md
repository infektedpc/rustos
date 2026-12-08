# rustos-nvme

NVMe storage driver for RustOS: controller registers, submission /
completion queues, admin + I/O commands, and a `BlockDevice` driver.
`no_std` outside tests, core + alloc only, zero external crates.

## Layout

| File | Contents |
| --- | --- |
| `src/registers.rs` | Register map (CAP/VS/CC/CSTS/AQA/ASQ/ACQ), capability parsing, `Mmio` trait + `MockMmio` |
| `src/queue.rs` | SQ (64-byte entries) / CQ (16-byte entries) rings, phase bit, `QueuePair` |
| `src/commands.rs` | Admin + I/O command builders, Identify Controller/Namespace parsing |
| `src/block.rs` | `BlockDevice` trait + `MockBlockDevice` (in-memory disk) |
| `src/driver.rs` | `NvmeDriver` init sequence, namespace discovery, block I/O, `NvmeBackend` + `MockBackend` |

## Init sequence

```text
1. CC.EN = 0, wait for CSTS.RDY = 0        (controller disabled)
2. Set AQA, ASQ, ACQ                       (admin queues, 64 entries)
3. CC.EN = 1, wait for CSTS.RDY = 1        (controller enabled)
4. Identify Controller (admin, CNS=1)
5. Create I/O CQ 1, Create I/O SQ 1        (admin)
6. Identify Namespace 1 (admin, CNS=0)
7. Namespace size + LBA format -> block size / block count
```

## Queue model

One submission queue (host writes 64-byte commands, advances the
tail, rings the SQ doorbell) and one completion queue (controller
writes 16-byte completions, host reads them, advances the head, rings
the CQ doorbell). The phase bit distinguishes a fresh completion from
the previous lap's stale entry: it starts at 1 and flips every time
the head wraps.

Transfers are split into at most 8 KiB per command (two 4 KiB pages:
PRP1 + PRP2); larger buffers are issued as multiple commands.

## How the kernel wires it in

```text
PCI scan (class 01h, subclass 08h, prog-if 02h)
  -> rustos-nvme probe (is_nvme_device)
  -> NvmeDriver::init()            // registers + admin queues + identify
  -> BlockDevice                   // read_blocks / write_blocks / flush
  -> rustfs (rustos-fs) on top of the block device
```

```rust
use rustos_nvme::{NvmeDriver, IdentityDma};
use rustos_nvme::driver::MockBackend; // real kernel: a QueuePair backend
use rustos_nvme::registers::MockMmio; // real kernel: volatile MMIO

let mut driver = NvmeDriver::new(MockMmio::new(0x2000), MockBackend::new(2048, 512), IdentityDma);
driver.init().unwrap();
let mut buf = [0u8; 512];
driver.read_blocks(0, &mut buf).unwrap();
```

## The `rustos-storage` seam

`rustos-storage` is being built in parallel and does not exist yet in
this tree. This crate defines its own `BlockDevice` trait in
`src/block.rs` — the contract `rustos-storage` is expected to consume
(block size / block count, whole-block `read_blocks` /
`write_blocks`, `flush`). When `rustos-storage` lands it should use
this trait as-is, or the trait should move there and be re-exported
here.

## Test

```sh
cargo test
```

## Limitations

- **Not live-tested** — QEMU is not installed on this VM and there
  is no real NVMe hardware here; everything is verified against mock
  MMIO and a mock backend. No command has ever reached a real
  controller.
- No real DMA on the host: the mock backend treats PRP addresses as
  host pointers (valid in tests); a real kernel must supply DMA
  buffers from `rustos-memory`'s frame allocator and a `Dma`
  implementation that translates them.
- No MSI-X programming yet — interrupts are the legacy PCI line until
  MSI-X support lands (see `rustos-interrupts`).
- Only the first namespace is discovered; no multi-namespace support.
- No SMART / health log, no power management, no firmware update,
  no Format NVM, no reservations.
- No PRP lists: a single command covers at most two pages (8 KiB);
  larger transfers are split into multiple commands by the driver.
