//! `rust-terminal` — RustOS terminal client, first slice.
//!
//! A Wayland `xdg_toplevel` window running a shell in a pty:
//! pty output renders as text (the launcher's built-in 5x7
//! bitmap font), keyboard input goes to the pty, and window
//! resizes update the pty's winsize. The terminal quits when
//! the shell exits — its lifetime is the shell's lifetime. See
//! the crate README for how to run it, the ANSI subset, and
//! what is NOT in this slice.

pub mod client;
pub mod keys;
pub mod pty;
pub mod render;
pub mod search;
pub mod term;

pub use client::{run, TerminalEvent, TerminalOptions};
pub use pty::Pty;
pub use term::Terminal;
