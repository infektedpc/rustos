//! `rust-files` — RustOS file manager, first slice.
//!
//! A Wayland `xdg_toplevel` window listing one directory:
//! directories first, then files, each sorted alphabetically.
//! Keyboard (Up/Down to select, Enter to open a directory or
//! show a file's info, Backspace/Left for the parent, `.` to
//! toggle hidden files, Esc to quit) and pointer (hover to
//! select, click to select, double-click to open, wheel to
//! scroll). There is no editor app yet, so Enter on a file
//! shows its info in the status line — it does not fake an
//! "open". See the crate README for how to run it and what is
//! NOT in this slice.

pub mod client;
pub mod model;
pub mod ui;

pub use client::{run, FilesEvent, FilesOptions};
pub use model::{Browser, Entry, EntryKind, OpenOutcome};
