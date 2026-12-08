# rustos-usb

USB stack for RustOS: an xHCI host controller driver, device
enumeration, HID (keyboard/mouse), and USB Mass Storage (Bulk-Only
Transport + SCSI). `no_std` outside tests (core + alloc only, zero
external crates), so it links into the kernel. Every hardware
register is behind a trait with an in-memory mock, so the whole
stack is unit-testable on the host.

## Layout

```text
  HID keyboard/mouse        Mass Storage (BOT + SCSI)
               \                     /
                device enumeration (reset -> address -> configure)
                             |
               xHCI host controller (rings, slots, ports)
                             |
               PCI (xHCI function, class 0x0C/0x03/0x30)
```

| Module | What it does |
|---|---|
| `descriptor` | Device / config / interface / endpoint / string descriptors: parse, build, walk |
| `xhci` | xHCI capability + operational registers, TRBs, transfer rings, slot enable |
| `enumeration` | Enumeration state machine + device tree (address allocation, hub depth) |
| `hid` | HID report-descriptor parser, boot keyboard/mouse report decoding, HID usage -> ASCII |
| `mass_storage` | BOT CBW/CSW, SCSI READ(10)/WRITE(10)/INQUIRY/READ CAPACITY, `BlockDevice` trait |

## Build / test

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test
cargo build --target x86_64-unknown-none   # no_std build, stable 1.99.1
```

## How the kernel wires it in

1. PCI scan (`rustos-nic`'s `enumerate_bus0` pattern) finds a device
   with class `0x0C`, subclass `0x03`, prog-if `0x30` — an xHCI
   controller. `rustos_usb::probe(class, subclass, prog_if)` checks this.
2. Map its BAR0 (MMIO), read capabilities, `reset()` then `start(dcbaa)`.
3. On a port-status-change interrupt (PIC IRQ, e.g. IRQ 11 -> vector 43
   after the remap in `rustos-interrupts`, or an MSI vector), reset the
   port and run `Enumerator` through reset -> device descriptor ->
   SET_ADDRESS -> config -> SET_CONFIGURATION.
4. Dispatch by interface class: HID (class 3) -> `HidParser` on the
   interrupt-IN endpoint; Mass Storage BOT (class 8, subclass 6,
   proto 0x50) -> `MassStorageDevice` on the bulk endpoints, which
   exposes `BlockDevice` (512-byte sectors) for `rustos-fs`.

## Limitations

- **xHCI only** — no UHCI/OHCI/EHCI controllers yet.
- **No hubs beyond one level** — `hub_depth` is tracked, but hub
  enumeration (port power, TT) is not implemented.
- **No isochronous transfers** — interrupt + bulk + control only.
- **No real DMA on the host** — TRB addresses in tests are fake;
  a kernel must supply real DMA buffers (from `rustos-memory`'s
  frame allocator) and a real DCBAA.
- **Not live-tested** — QEMU is not installed on this VM and there
  is no real USB hardware here; everything is verified against
  mock MMIO / mock bulk transports on the host.
- HID key mapping is US layout only; the mouse report assumes the
  3-byte boot protocol (optional wheel byte).
