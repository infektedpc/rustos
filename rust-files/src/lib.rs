//! `rust-files` — RustOS file manager, first slice.
//!
//! A Wayland `xdg_toplevel` window listing one directory:
//! directories first, then files, each sorted alphabetically.
//! Keyboard (Up/Down to select, Enter to open a directory or
//! show a file's info, Backspace/Left for the parent,
//! Alt+Left/Right for back/forward history, Space /
//! Shift+arrows / Ctrl+A to multi-select, Delete to delete
//! the checked entries after a confirmation, `.` to toggle
//! hidden files, Esc to quit) and pointer (header
//! Back/Forward/Up/Delete buttons, hover to select, click to
//! select, double-click to open, side buttons for history,
//! wheel to scroll). Deletion is permanent (no trash) and
//! non-empty directories are refused. There is no editor app
//! yet, so Enter on a file
//! shows its info in the status line — it does not fake an
//! "open". See the crate README for how to run it and what is
//! NOT in this slice.

pub mod client;
pub mod model;
pub mod ui;

pub use client::{run, FilesEvent, FilesOptions};
pub use model::{Browser, DeletePlan, DeleteReport, Entry, EntryKind, OpenOutcome};
