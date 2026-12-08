# rustos-drivers

`no_std` drivers for a Rust OS. No external crates.

| Driver | Hardware | Notes |
|---|---|---|
| `vga` | VGA text mode, 80×25 @ 0xB8000 | colour, cursor (via 0x3D4/0x3D5), scrolling |
| `uart` | UART 16550, COM1 0x3F8 / COM2 0x2F8 | 8N1, FIFO, baud divisor = 115200/baud |
| `keyboard` | PS/2, scancode set 1, ports 0x60/0x64 | shift + Caps Lock, extended codes ignored |
| `pit` | PIT 8253/8254, channel 0, 1_193_182 Hz | divisor / frequency math, mode-3 init |
| `ports` | `PortIo` trait, `MockPorts`, `RealPorts` (x86_64) | host-testable layer |

## Build / test

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo test
```

The crate is `#![no_std]` outside tests. Every driver is generic over
`PortIo`, so host tests use `MockPorts` (in-memory fake ports, 0x0000–0x03FF,
with a write log) and a kernel uses `RealPorts`.

## Usage

```rust
use rustos_drivers::{MockPorts, SerialPort, COM1, Keyboard, VgaText, Colour};
use rustos_drivers::pit;

// Serial
let mut uart = SerialPort::new(COM1, MockPorts::new());
uart.init(115200);
uart.write_str("hello\r\n");

// VGA (buffer supplied by the caller; on hardware use VgaText::at_b8000)
let mut buf = [0u16; 80 * 25];
let mut vga = VgaText::new(&mut buf, Colour::White, Colour::Black);
vga.write_str("Hello, RustOS");

// Keyboard
let mut kb = Keyboard::new();
assert_eq!(kb.handle_scancode(0x1E), Some('a')); // 'a' make-code

// PIT: 100 Hz ticks
let mut ports = MockPorts::new();
rustos_drivers::pit::init(&mut ports, 100);
assert_eq!(rustos_drivers::pit::divisor_for_hz(100), 11931);
```

## Limitations

- `RealPorts` is x86_64 only; other targets must implement `PortIo`.
- Keyboard returns ASCII only — extended keys (arrows, F-keys) are
  consumed and return `None`; no keymap beyond US set 1.
- UART `write_byte` uses a bounded spin (100k polls) instead of blocking
  forever, so a dead transmitter cannot hang the kernel.
- VGA has no hardware cursor *read*; `set_cursor_hw` only writes it.
