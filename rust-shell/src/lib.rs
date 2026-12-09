//! `rust-shell` — RustOS desktop shell/launcher, first slice.
//!
//! A minimal Wayland client: it opens one `xdg_toplevel` window
//! on the compositor's socket and draws a launcher — the services
//! the supervisor runs, plus a clock and a status line. Keyboard
//! only (Up/Down to select, Enter to launch, Esc to quit): the
//! compositor never sends pointer events in this slice, so there
//! is nothing to point with yet.
//!
//! Launching is real: Enter sends `Start` to the supervisor over
//! the initctl control socket, and the row flips to RUNNING when
//! the supervisor confirms it. See the crate README for how to
//! run it and what is NOT in this slice.

pub mod client;
pub mod font;
pub mod launch;
pub mod ui;

pub use client::{run, ShellEvent, ShellOptions};
pub use launch::SupervisorClient;
pub use ui::{AppEntry, AppState, Launcher};
