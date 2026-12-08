//! rustos-drivers — no_std drivers for a Rust OS. No external crates.
//!
//! Every driver is generic over the [`ports::PortIo`] trait, so on the host
//! it runs against [`ports::MockPorts`] (in-memory fake ports) and on real
//! hardware against [`ports::RealPorts`] (x86_64 `in`/`out` instructions).
//! The VGA driver works on a caller-supplied `&mut [u16]` text buffer.
#![cfg_attr(not(test), no_std)]

pub mod keyboard;
pub mod pit;
pub mod ports;
pub mod uart;
pub mod vga;

pub use keyboard::{Keyboard, Ps2Keyboard};
pub use pit::{divisor_for_hz, frequency_for_divisor};
pub use ports::{MockPorts, PortIo};
pub use uart::{SerialPort, COM1, COM2};
pub use vga::{Colour, VgaText};
