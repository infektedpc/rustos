//! `rust-files` — RustOS file manager.
//!
//! A Wayland `xdg_toplevel` window listing one directory:
//! directories first, then files, each sorted alphabetically.
//! Keyboard (Up/Down to select, Enter to open a directory or
//! show a file's info, Backspace/Left for the parent,
//! Alt+Left/Right for back/forward history, Space /
//! Shift+arrows / Ctrl+A to multi-select, Ctrl+C/X/V to
//! copy/cut/paste via the internal clipboard, F2 to rename,
//! Ctrl+Shift+N for a new folder, Delete to delete the
//! checked entries after a confirmation, `.` to toggle
//! hidden files, Esc to quit) and pointer (header
//! Back/Forward/Up buttons, toolbar Copy/Cut/Paste/Rename/
//! New Folder/Delete buttons, hover to select, click to
//! select, double-click to open, side buttons for history,
//! wheel to scroll). Deletion is permanent (no trash) and
//! non-empty directories are refused; paste never overwrites
//! (conflicts auto-suffix). There is no editor app
//! yet, so Enter on a file
//! shows its info in the status line — it does not fake an
//! "open". See the crate README for how to run it and what is
//! NOT in this slice.

pub mod client;
pub mod model;
pub mod ui;

pub use client::{run, FilesEvent, FilesOptions};
pub use model::{
    Browser, Clipboard, ClipboardItem, ClipboardMode, DeletePlan, DeleteReport, EditKind,
    EditState, Entry, EntryKind, OpenOutcome, PasteReport,
};
