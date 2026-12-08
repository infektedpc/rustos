# rustos-nic

`no_std` NIC drivers for RustOS: PCI enumeration, the Intel e1000
gigabit driver, virtio-net, and the `NetworkDevice` trait the network
stack (`rustos-net`) consumes. Core + alloc only, zero external crates.

## Supported hardware

| Device | Vendor:Device | Driver |
|---|---|---|
| Intel 82540EM Gigabit Ethernet | 0x8086:0x100E | `e1000` (QEMU's default NIC) |
| Intel 82545EM Gigabit Ethernet | 0x8086:0x100F | `e1000` |
| Intel 82574L Gigabit Ethernet | 0x8086:0x10D3 | `e1000` |
| Intel 82576 Gigabit Ethernet | 0x8086:0x10C9 | `e1000` |
| Virtio network (legacy) | 0x1AF4:0x1000 | `virtio` |
| Virtio network (modern) | 0x1AF4:0x1041 | `virtio` |

Use `rustos_nic::probe(vendor, device)` to pick a driver for a PCI
device found by `pci::enumerate_bus0`.

## Modules

- `ports` — `PortIo` trait + `MockPorts` (covers 0x0000..0x0FFF, so
  the PCI ports 0xCF8/0xCFC are in range) + x86_64 `RealPorts`.
  Same contract as `rustos-drivers::ports` / `rustos-interrupts::ports`,
  self-contained, plus 32-bit access.
- `pci` — config-space access via 0xCF8/0xCFC (`PciConfigSpace`),
  `PciDevice` header parsing, BAR decoding (memory / I/O / 64-bit),
  capability walk (MSI, MSI-X), bus-0 enumeration, `MockPci`.
- `e1000` — register map, `Mmio` trait + `MockMmio`, 16-byte RX/TX
  descriptor rings, reset, MAC read, link status, RX/TX ring setup,
  transmit / receive. Frame data is never copied: the caller owns
  the DMA buffers and hands the driver their physical addresses.
- `virtio` — feature negotiation (requires `VERSION_1`), device
  config parsing (MAC, MTU), virtqueue descriptor chains, available
  / used rings, legacy + modern transport constants.
- `device` — `NetworkDevice` trait (`mac_address`, `link_up`, `mtu`,
  `send_frame`, `recv_frame`), `MacAddress`, `NetError`, and
  `MockNic`, an in-memory loopback NIC for tests.

## e1000 descriptor rings

```text
TX ring (driver -> NIC)              RX ring (NIC -> driver)
  TDH = next descriptor to clean       RDH = next descriptor to check
  TDT = next descriptor to fill        RDT = last descriptor freed
  TxDesc.cmd: EOP | IFCS | RS          RxDesc.status: DD | EOP
```

## How the kernel wires it in

```text
1. PCI scan: enumerate_bus0(&mut PciConfigSpace::new(RealPorts))
2. For each network-class device: probe(vendor, device)
3. e1000: map BAR0 (memory BAR) -> Mmio impl (volatile reads/writes)
   reset() -> read MAC -> init_rx / init_tx -> enable_interrupts(RXT0|LSC)
4. virtio-net: negotiate features -> set up virtqueues 0 (RX) and 1 (TX)
5. IRQ: e1000 is usually IRQ 11 (PIC vector 43 after the remap in
   rustos-interrupts; see its IRQ table). The IRQ handler calls the
   driver's receive poll and hands frames to rustos-net.
6. The driver presents itself to the stack as a NetworkDevice.
```

## Build / test

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test
```

## Limitations (honest)

- **Not live-tested.** QEMU is not installed on this VM and there is
  no real NIC hardware here, so no frame has ever crossed a real
  wire with this driver. Everything is verified against mock MMIO /
  mock PCI config space on the host.
- No real DMA on the host: descriptor `buffer_addr` values in tests
  are fake physical addresses; a kernel must supply real DMA buffers
  (from `rustos-memory`'s frame allocator) and flush/invalidate
  caches where the platform requires it.
- No link negotiation beyond reading STATUS.LU, no auto-negotiation
  control, no jumbo frames (max 1518 bytes), no checksum/TSO offload
  wiring (the virtio feature bits are negotiated; the e1000 TX
  descriptors do not set up context descriptors yet).
- No MSI/MSI-X programming yet — interrupts are the legacy PIC line
  (IRQ 11 on QEMU) until `rustos-interrupts`' MSI support lands.
- virtio-net covers the queue/feature model only; the legacy I/O-port
  and modern PCI-capability register poking is a thin transport layer
  the kernel still has to supply.
