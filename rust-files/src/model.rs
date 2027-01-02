//! The file-browser model: one directory listing, a selection,
//! and the navigation rules. Pure filesystem state — no
//! Wayland — so the listing, sorting, and navigation are
//! unit-testable against temp directories.
//!
//! Rules:
//! - Directories first (a symlink to a directory counts as a
//!   directory for ordering, but keeps its symlink marker),
//!   then everything else; each group sorted alphabetically,
//!   case-insensitive (ties broken case-sensitively so the
//!   order is stable).
//! - Hidden entries (name starts with `.`) are excluded unless
//!   `show_hidden` is on; off by default.
//! - Up/Down **clamp** at the ends (no wrap — Home/End jump to
//!   the first/last entry). This is a deliberate difference
//!   from the launcher, whose short service list wraps: a long
//!   directory listing that wraps from the last file back to
//!   the first directory on one extra Down is a surprise.
//! - Errors never crash and never lose the current listing:
//!   opening a directory that cannot be read (permission
//!   denied, vanished since the listing) leaves the browser
//!   where it was and puts the reason in the status line.
//! - A start directory that does not exist (or is not a
//!   directory, or cannot be read) falls back to `/` with a
//!   status note saying so.
//! - Browser-style history: navigating (into a directory, or
//!   to the parent) pushes the directory left behind onto the
//!   back stack and clears the forward stack. Back/Forward
//!   walk the stacks. A history entry that has vanished (or
//!   become unreadable) reports an error, stays put, and is
//!   discarded so the next Back can reach the entry behind
//!   it — the rest of both stacks is untouched.
//! - Multi-select: entries can be *checked* (Space /
//!   Shift+arrows / Ctrl+A in the client) independently of
//!   the cursor row. The checked set holds names in the
//!   current directory only and is cleared on every
//!   successful navigation, so a stale selection can never
//!   delete files in a directory the user has left. Toggling
//!   hidden files prunes checks that are no longer visible.
//! - Deletion is two-step and permanent (no trash in this
//!   slice): `begin_delete` snapshots a plan for the
//!   confirmation UI, `confirm_delete` executes it.
//!   Files and symlinks unlink (a symlink's target is never
//!   touched); empty directories delete; **non-empty
//!   directories are refused** in this slice — the plan says
//!   so up front and the report repeats it. Partial failures
//!   are reported item by item, never silently skipped.
//! - Copy/cut/paste uses an **internal clipboard** (no
//!   `wl_data_device` yet, so it does not interoperate with
//!   other apps): Ctrl+C/X take the checked items (or the
//!   cursor row), the clipboard survives navigation, Ctrl+V
//!   pastes into the current directory. Copy is recursive
//!   (symlinks recreated as links, never followed); cut is a
//!   move (rename, with a copy+delete fallback across
//!   filesystems). Paste **never overwrites**: a taken name
//!   is auto-suffixed (`name copy`, `name copy 2`, …) and
//!   the report names the final names. Pasting a directory
//!   into itself or its own subdirectory is refused per
//!   item; cut-pasting into the directory the items were cut
//!   from is refused whole. Partial failures are reported
//!   item by item; cut items that moved leave the clipboard,
//!   failures stay.
//! - Rename (F2) and new folder (Ctrl+Shift+N) share a
//!   text-field prompt. The prefilled text starts selected:
//!   typing replaces it, arrow keys edit in place. Empty
//!   names, names containing `/`, `.`/`..`, and names that
//!   already exist are refused with the reason in the status
//!   line and the prompt stays open to fix the name.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What an entry is, by its own metadata (a symlink is a
/// symlink even when it points at a directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
    Symlink,
    /// Sockets, fifos, devices, or an entry whose metadata
    /// could not be read (it vanished mid-listing).
    Other,
}

impl EntryKind {
    /// The row marker: `[D]` / `[F]` / `[L]` / `[-]`.
    pub fn marker(self) -> &'static str {
        match self {
            EntryKind::Dir => "[D]",
            EntryKind::File => "[F]",
            EntryKind::Symlink => "[L]",
            EntryKind::Other => "[-]",
        }
    }
}

/// One listed entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    /// True when Enter navigates into it: a directory, or a
    /// symlink whose target is a directory.
    pub is_dir: bool,
    /// Size in bytes for files (the target's size for a symlink
    /// that resolves, the link's own size otherwise). `None`
    /// for directories and unreadable entries.
    pub size: Option<u64>,
    /// Last-modified time (the target's for a resolving
    /// symlink), when the filesystem reports one.
    pub modified: Option<SystemTime>,
}

/// What opening the selected entry did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenOutcome {
    /// Navigated into a directory; the new current path.
    Navigated(PathBuf),
    /// A file (or other non-directory): its info is in the
    /// status line. There is no editor app yet, so this is
    /// the honest "open" — see the README.
    Info(String),
    /// Nothing was selected (empty listing).
    Empty,
    /// The entry could not be opened; the browser stayed put
    /// and the reason is in the status line.
    Error(String),
}

/// One item in a delete plan: a checked entry, snapshotted
/// when the confirmation was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteItem {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    /// Why this item will NOT be deleted (a non-empty
    /// directory, in this slice), when that is already known
    /// at plan time. `None` means deletion will be attempted.
    pub refusal: Option<String>,
}

/// A pending deletion awaiting confirmation. The UI lists
/// these items; nothing is removed until `confirm_delete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletePlan {
    pub items: Vec<DeleteItem>,
}

impl DeletePlan {
    /// How many items deletion will actually be attempted on
    /// (the rest are refused up front).
    pub fn attempt_count(&self) -> usize {
        self.items.iter().filter(|i| i.refusal.is_none()).count()
    }
}

/// The outcome of a confirmed deletion, item by item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteReport {
    /// Names actually deleted.
    pub deleted: Vec<String>,
    /// (name, reason) for everything that remains.
    pub failed: Vec<(String, String)>,
}

impl DeleteReport {
    /// The status-line summary: `DELETED 3 ITEMS`, or
    /// `DELETED 2, FAILED 1: NAME - REASON` naming the first
    /// failure (the full list is in `failed`).
    pub fn summary(&self) -> String {
        match (self.deleted.len(), self.failed.len()) {
            (n, 0) => format!("DELETED {n} ITEM{}", if n == 1 { "" } else { "S" }),
            (n, f) => {
                let (name, reason) = &self.failed[0];
                format!("DELETED {n}, FAILED {f}: {name} - {reason}")
            }
        }
    }
}

/// Whether the clipboard holds copies or cuts (moves).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    Copy,
    Cut,
}

/// One clipboard item: a name and its absolute source path,
/// snapshotted at copy/cut time. The path is built from the
/// canonical current directory, so it stays comparable with
/// `cwd` (also canonical) for the paste-into-itself check
/// even when the directory was entered through a symlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardItem {
    pub name: String,
    pub path: PathBuf,
}

/// The internal clipboard. Internal only: there is no
/// `wl_data_device` yet, so copy/paste does not interoperate
/// with other apps (documented in the README). It survives
/// navigation — that is the point — unlike the checked set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clipboard {
    pub mode: ClipboardMode,
    pub items: Vec<ClipboardItem>,
    /// The directory the items were copied/cut from
    /// (canonical). Cut-pasting back into it is refused.
    pub source_dir: PathBuf,
}

impl Clipboard {
    /// The footer label: `2 COPIED` / `1 CUT`.
    pub fn label(&self) -> String {
        match self.mode {
            ClipboardMode::Copy => format!("{} COPIED", self.items.len()),
            ClipboardMode::Cut => format!("{} CUT", self.items.len()),
        }
    }
}

/// The outcome of a paste, item by item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteReport {
    /// Final names in the destination (after conflict
    /// suffixing), in clipboard order.
    pub pasted: Vec<String>,
    /// (source name, reason) for everything that did not
    /// paste.
    pub failed: Vec<(String, String)>,
}

impl PasteReport {
    /// The status-line summary: `PASTED 1 ITEM: NAME COPY`
    /// (final names, so a conflict suffix is visible), or
    /// `PASTED 2, FAILED 1: NAME - REASON` naming the first
    /// failure (the full list is in `failed`).
    pub fn summary(&self) -> String {
        match (self.pasted.len(), self.failed.len()) {
            (n, 0) => format!(
                "PASTED {n} ITEM{}: {}",
                if n == 1 { "" } else { "S" },
                self.pasted.join(", ")
            ),
            (n, f) => {
                let (name, reason) = &self.failed[0];
                format!("PASTED {n}, FAILED {f}: {name} - {reason}")
            }
        }
    }
}

/// What the text-field prompt is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditKind {
    /// Rename `original`, a name in the current directory.
    Rename { original: String },
    /// Create a new folder in the current directory.
    NewFolder,
}

/// A rename / new-folder prompt in progress. The prefilled
/// text starts *selected* (`fresh`): the first typed
/// character replaces it whole, like other file managers;
/// arrow keys / Home / End drop the selection and edit in
/// place. The font folds lowercase to uppercase for display;
/// `text` keeps its real case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditState {
    pub kind: EditKind,
    pub text: String,
    /// Cursor position: a byte index into `text`, always on
    /// a char boundary.
    pub cursor: usize,
    pub fresh: bool,
}

/// Human-readable size: `512 B`, `1.5 KB`, `2 MB`, … Binary
/// units (1024-based), one decimal place, `.0` trimmed.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if (value.fract()).abs() < 0.05 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Format a time as `YYYY-MM-DD HH:MM` in UTC. UTC, not local
/// time: the initramfs has no timezone database (the same
/// choice the launcher clock makes). No chrono dependency for
/// one format string — the civil-date conversion is the
/// standard days-from-epoch algorithm.
pub fn format_time_utc(t: SystemTime) -> Option<String> {
    let secs = t.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let hh = day_secs / 3600;
    let mm = (day_secs % 3600) / 60;
    Some(format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}"))
}

/// List `dir`: directories first, then the rest, each group
/// sorted alphabetically (case-insensitive). Hidden entries
/// are excluded unless `show_hidden`. An entry whose metadata
/// cannot be read is still listed (kind `Other`) — one
/// vanished file must not fail the whole listing. The only
/// error is `dir` itself being unreadable.
pub fn list_dir(dir: &Path, show_hidden: bool) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let item = match item {
            Ok(item) => item,
            // One unreadable slot in the directory: skip it,
            // the rest of the listing is still useful.
            Err(_) => continue,
        };
        let name = item.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let path = item.path();
        let link_meta = std::fs::symlink_metadata(&path).ok();
        let kind = match &link_meta {
            Some(m) if m.file_type().is_symlink() => EntryKind::Symlink,
            Some(m) if m.is_dir() => EntryKind::Dir,
            Some(m) if m.is_file() => EntryKind::File,
            _ => EntryKind::Other,
        };
        // Followed metadata: what Enter would actually reach.
        let target_meta = std::fs::metadata(&path).ok();
        let is_dir = target_meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = if is_dir || (kind == EntryKind::Symlink && target_meta.is_none()) {
            // Directories have no size; a broken symlink has
            // no target size (the link's own length would be
            // a lie — `file_info` says BROKEN SYMLINK instead).
            None
        } else {
            target_meta
                .as_ref()
                .map(|m| m.len())
                .or_else(|| link_meta.as_ref().map(|m| m.len()))
        };
        let modified = target_meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .or_else(|| link_meta.as_ref().and_then(|m| m.modified().ok()));
        entries.push(Entry {
            name,
            path,
            kind,
            is_dir,
            size,
            modified,
        });
    }
    entries.sort_by(|a, b| {
        // Directories first, then alphabetical case-insensitive,
        // ties broken case-sensitively for a stable order.
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// The browser: current directory, its listing, the selection,
/// the scroll offset (first visible entry), the status line,
/// the back/forward history stacks, the checked
/// (multi-selected) entry names, any pending delete plan, the
/// internal clipboard, and any rename/new-folder prompt.
/// `viewport` is how many rows the window shows; the client
/// updates it on resize, and every selection move keeps the
/// selection inside the visible window.
pub struct Browser {
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub selected: usize,
    pub scroll: usize,
    pub show_hidden: bool,
    pub status: String,
    viewport: usize,
    /// Directories Back would return to (last = next Back).
    back_stack: Vec<PathBuf>,
    /// Directories Forward would return to (last = next).
    forward_stack: Vec<PathBuf>,
    /// Checked entry names in `cwd` (multi-select). Cleared
    /// on every successful navigation.
    checked: HashSet<String>,
    /// A deletion awaiting confirmation, if any.
    pending_delete: Option<DeletePlan>,
    /// The internal clipboard, if anything was copied/cut.
    /// Survives navigation (unlike `checked`).
    clipboard: Option<Clipboard>,
    /// A rename / new-folder prompt in progress, if any.
    edit: Option<EditState>,
}

/// History stacks are capped so a long session cannot grow
/// them without bound; the oldest entries drop off.
const HISTORY_CAP: usize = 100;

impl Browser {
    /// Open at `start`. A start that does not exist, is not a
    /// directory, or cannot be read falls back to `/` with a
    /// status note (documented behaviour — the app always
    /// opens somewhere usable).
    pub fn new(start: &Path) -> Browser {
        let mut browser = Browser {
            cwd: PathBuf::from("/"),
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
            show_hidden: false,
            status: String::new(),
            viewport: 10,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            checked: HashSet::new(),
            pending_delete: None,
            clipboard: None,
            edit: None,
        };
        match browser.load(start) {
            Ok(()) => browser,
            Err(e) => {
                let note = format!("CANNOT OPEN {}: {e}", start.display());
                // Fall back to `/`. If even that fails, open
                // with an empty listing and the error showing —
                // never a crash.
                if let Err(e2) = browser.load(Path::new("/")) {
                    browser.entries.clear();
                    browser.set_status(format!("{note} - AND / FAILED: {e2}"));
                } else {
                    browser.set_status(format!("{note} - SHOWING /"));
                }
                browser
            }
        }
    }

    /// Replace the listing with `dir`'s. On success `cwd`
    /// becomes the canonical path (so a symlink to a directory
    /// shows where it actually landed) and the selection resets
    /// to the first entry. On failure nothing changes.
    fn load(&mut self, dir: &Path) -> Result<(), String> {
        let entries =
            list_dir(dir, self.show_hidden).map_err(|e| format!("{}: {e}", dir.display()))?;
        self.cwd = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.entries = entries;
        self.selected = 0;
        self.scroll = 0;
        Ok(())
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    /// The selected entry, if the listing is non-empty.
    pub fn selected_entry(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    /// Tell the model how many rows the window shows, so
    /// selection moves and scrolling clamp correctly.
    pub fn set_viewport(&mut self, rows: usize) {
        self.viewport = rows.max(1);
        self.clamp_scroll();
        self.ensure_visible();
    }

    pub fn viewport(&self) -> usize {
        self.viewport
    }

    fn max_scroll(&self) -> usize {
        self.entries.len().saturating_sub(self.viewport)
    }

    fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }

    /// Scroll just enough that the selection is visible.
    fn ensure_visible(&mut self) {
        if self.entries.is_empty() {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.viewport {
            self.scroll = self.selected + 1 - self.viewport;
        }
        self.clamp_scroll();
    }

    /// Move the selection up one, clamping at the top.
    pub fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
        self.ensure_visible();
    }

    /// Move the selection down one, clamping at the bottom.
    pub fn move_down(&mut self) {
        if !self.entries.is_empty() {
            self.selected = (self.selected + 1).min(self.entries.len() - 1);
        }
        self.ensure_visible();
    }

    /// Move the selection by `delta` rows (PageUp/PageDown),
    /// clamping at both ends.
    pub fn move_by(&mut self, delta: i32) {
        if self.entries.is_empty() {
            return;
        }
        let last = (self.entries.len() - 1) as i64;
        self.selected = (self.selected as i64 + delta as i64).clamp(0, last) as usize;
        self.ensure_visible();
    }

    pub fn select_first(&mut self) {
        self.selected = 0;
        self.ensure_visible();
    }

    pub fn select_last(&mut self) {
        self.selected = self.entries.len().saturating_sub(1);
        self.ensure_visible();
    }

    /// Select entry `index` (pointer hover/click). Out of
    /// range is a no-op. Returns true when the selection moved.
    pub fn select(&mut self, index: usize) -> bool {
        if index >= self.entries.len() || index == self.selected {
            return false;
        }
        self.selected = index;
        self.ensure_visible();
        true
    }

    /// Scroll the list by `delta` rows (mouse wheel) without
    /// moving the selection. The selection may scroll out of
    /// view; the next keyboard move scrolls it back.
    pub fn scroll_by(&mut self, delta: i32) {
        let max = self.max_scroll() as i64;
        self.scroll = (self.scroll as i64 + delta as i64).clamp(0, max) as usize;
    }

    /// Toggle hidden files and re-list, keeping the selection
    /// on the same entry when it is still visible.
    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        let keep = self.selected_entry().map(|e| e.name.clone());
        match list_dir(&self.cwd, self.show_hidden) {
            Ok(entries) => {
                self.entries = entries;
                // Checks on entries no longer visible (hidden
                // files just toggled off) are pruned: Delete
                // must never act on something not on screen.
                let visible: HashSet<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
                self.checked.retain(|name| visible.contains(name.as_str()));
                self.selected = keep
                    .and_then(|name| self.entries.iter().position(|e| e.name == name))
                    .unwrap_or(0);
                self.ensure_visible();
                self.set_status(if self.show_hidden {
                    "HIDDEN FILES SHOWN"
                } else {
                    "HIDDEN FILES HIDDEN"
                });
            }
            Err(e) => {
                // The directory became unreadable between
                // listings: keep the old listing, say why.
                self.set_status(format!("CANNOT RE-READ {}: {e}", self.cwd.display()));
            }
        }
    }

    /// Open the selected entry. A directory (or symlink to
    /// one) navigates; anything else shows its info in the
    /// status line. A directory that cannot be read leaves
    /// the browser where it was, with the reason showing.
    pub fn open_selected(&mut self) -> OpenOutcome {
        let Some(entry) = self.selected_entry().cloned() else {
            self.set_status("NOTHING TO OPEN");
            return OpenOutcome::Empty;
        };
        if entry.is_dir {
            let from = self.cwd.clone();
            match self.load(&entry.path) {
                Ok(()) => {
                    self.record_navigation(from);
                    self.set_status(String::new());
                    OpenOutcome::Navigated(self.cwd.clone())
                }
                Err(e) => {
                    let msg = format!("CANNOT OPEN {e}");
                    self.set_status(msg.clone());
                    OpenOutcome::Error(msg)
                }
            }
        } else {
            let info = file_info(&entry);
            self.set_status(info.clone());
            OpenOutcome::Info(info)
        }
    }

    /// Go to the parent directory, selecting the directory we
    /// came from when it is visible in the parent listing. At
    /// `/` there is no parent: stay, and say so. Returns the
    /// new path when it moved.
    pub fn go_parent(&mut self) -> Option<PathBuf> {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            self.set_status("ALREADY AT /");
            return None;
        };
        let came_from = self
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        let from = self.cwd.clone();
        match self.load(&parent) {
            Ok(()) => {
                self.record_navigation(from);
                if let Some(name) = came_from {
                    if let Some(i) = self.entries.iter().position(|e| e.name == name) {
                        self.selected = i;
                        self.ensure_visible();
                    }
                }
                self.set_status(String::new());
                Some(self.cwd.clone())
            }
            Err(e) => {
                self.set_status(format!("CANNOT OPEN {e}"));
                None
            }
        }
    }

    // -- history ------------------------------------------------

    /// Record a fresh navigation away from `from`: it becomes
    /// the next Back target, the forward stack clears
    /// (browser rules), and the checked set clears — checks
    /// belong to the directory they were made in. Any pending
    /// delete plan and edit prompt are dropped with them.
    /// The clipboard survives: pasting elsewhere is its job.
    fn record_navigation(&mut self, from: PathBuf) {
        if from != self.cwd {
            self.back_stack.push(from);
            if self.back_stack.len() > HISTORY_CAP {
                self.back_stack.remove(0);
            }
        }
        self.forward_stack.clear();
        self.checked.clear();
        self.pending_delete = None;
        self.edit = None;
    }

    pub fn can_back(&self) -> bool {
        !self.back_stack.is_empty()
    }

    pub fn can_forward(&self) -> bool {
        !self.forward_stack.is_empty()
    }

    pub fn can_up(&self) -> bool {
        self.cwd.parent().is_some()
    }

    /// Go Back to the previous directory. The directory left
    /// behind becomes the next Forward target. Landing in the
    /// parent of where we were selects the directory we came
    /// from (the `go_parent` consistency rule). A target that
    /// has vanished or become unreadable reports an error,
    /// stays put, and is discarded so the next Back reaches
    /// the entry behind it; the rest of both stacks and the
    /// checked set are untouched. Returns the new path when
    /// it moved.
    pub fn go_back(&mut self) -> Option<PathBuf> {
        self.walk_history(true)
    }

    /// Go Forward again after a Back. Same rules as
    /// `go_back`, mirrored.
    pub fn go_forward(&mut self) -> Option<PathBuf> {
        self.walk_history(false)
    }

    fn walk_history(&mut self, back: bool) -> Option<PathBuf> {
        let target = if back {
            self.back_stack.last().cloned()?
        } else {
            self.forward_stack.last().cloned()?
        };
        let from = self.cwd.clone();
        match self.load(&target) {
            Ok(()) => {
                if back {
                    self.back_stack.pop();
                    self.forward_stack.push(from.clone());
                } else {
                    self.forward_stack.pop();
                    self.back_stack.push(from.clone());
                }
                self.checked.clear();
                self.pending_delete = None;
                self.edit = None;
                // Landed in the parent of where we were:
                // select the directory we came from.
                if from.parent() == Some(self.cwd.as_path()) {
                    if let Some(name) = from.file_name().map(|n| n.to_string_lossy().into_owned()) {
                        if let Some(i) = self.entries.iter().position(|e| e.name == name) {
                            self.selected = i;
                            self.ensure_visible();
                        }
                    }
                }
                self.set_status(String::new());
                Some(self.cwd.clone())
            }
            Err(e) => {
                // Discard the dead entry; everything else —
                // current directory, listing, checks, the
                // other stack — stays exactly as it was.
                if back {
                    self.back_stack.pop();
                } else {
                    self.forward_stack.pop();
                }
                self.set_status(format!("CANNOT OPEN {e}"));
                None
            }
        }
    }

    // -- multi-select -------------------------------------------

    /// Is `name` checked (multi-selected) in this directory?
    pub fn is_checked(&self, name: &str) -> bool {
        self.checked.contains(name)
    }

    pub fn checked_count(&self) -> usize {
        self.checked.len()
    }

    /// Toggle the check on the cursor row (Space). Returns
    /// the new checked count.
    pub fn toggle_checked(&mut self) -> usize {
        if let Some(entry) = self.selected_entry() {
            let name = entry.name.clone();
            if !self.checked.remove(&name) {
                self.checked.insert(name);
            }
        }
        self.checked.len()
    }

    /// Check the cursor row, move by `delta`, and check the
    /// row landed on (Shift+Up/Down extends the selection).
    /// Clamps like plain movement; at the boundary the
    /// current row is still checked.
    pub fn extend_checked(&mut self, delta: i32) {
        if let Some(entry) = self.selected_entry() {
            self.checked.insert(entry.name.clone());
        }
        self.move_by(delta);
        if let Some(entry) = self.selected_entry() {
            self.checked.insert(entry.name.clone());
        }
    }

    /// Check every visible entry (Ctrl+A).
    pub fn check_all(&mut self) {
        self.checked = self.entries.iter().map(|e| e.name.clone()).collect();
    }

    pub fn clear_checked(&mut self) {
        self.checked.clear();
    }

    // -- deletion -----------------------------------------------

    /// The pending delete plan awaiting confirmation, if any.
    pub fn pending_delete(&self) -> Option<&DeletePlan> {
        self.pending_delete.as_ref()
    }

    /// Snapshot the checked entries into a delete plan for
    /// the confirmation UI. Nothing is deleted yet. Returns
    /// false (with a status note) when nothing is checked.
    /// Items are listed in listing order; non-empty real
    /// directories carry their refusal up front so the
    /// confirmation can say so before the operator commits.
    pub fn begin_delete(&mut self) -> bool {
        if self.checked.is_empty() {
            self.set_status("NOTHING SELECTED TO DELETE");
            return false;
        }
        let items = self
            .entries
            .iter()
            .filter(|e| self.checked.contains(&e.name))
            .map(|e| {
                let refusal = if e.kind == EntryKind::Dir && dir_is_nonempty(&e.path) {
                    Some("NOT EMPTY - WILL NOT DELETE".to_string())
                } else {
                    None
                };
                DeleteItem {
                    name: e.name.clone(),
                    path: e.path.clone(),
                    kind: e.kind,
                    refusal,
                }
            })
            .collect::<Vec<_>>();
        if items.is_empty() {
            // Checked names no longer in the listing (pruned
            // by a refresh): nothing honest to confirm.
            self.checked.clear();
            self.set_status("NOTHING SELECTED TO DELETE");
            return false;
        }
        self.pending_delete = Some(DeletePlan { items });
        true
    }

    /// Cancel the pending deletion. Nothing is deleted and
    /// the checked set is kept, so the operator can adjust it.
    pub fn cancel_delete(&mut self) {
        if self.pending_delete.take().is_some() {
            self.set_status("DELETE CANCELLED");
        }
    }

    /// Execute the pending plan. Files and symlinks unlink
    /// (a symlink's target is never touched); empty real
    /// directories remove; non-empty directories are refused
    /// (re-checked at execution time, not just plan time).
    /// Every item's outcome is reported — partial failures
    /// name exactly what remains and why. Afterwards the
    /// listing refreshes, deleted names leave the checked
    /// set, failed names stay checked, and the cursor clamps
    /// into the refreshed listing.
    pub fn confirm_delete(&mut self) -> Option<DeleteReport> {
        let plan = self.pending_delete.take()?;
        let mut report = DeleteReport {
            deleted: Vec::new(),
            failed: Vec::new(),
        };
        for item in &plan.items {
            match delete_one(item) {
                Ok(()) => report.deleted.push(item.name.clone()),
                Err(reason) => report.failed.push((item.name.clone(), reason)),
            }
        }
        // Refresh the listing in place (not `load`: the
        // cursor and the surviving checks carry over).
        match self.refresh(None) {
            Ok(()) => self.set_status(report.summary()),
            Err(e) => {
                self.set_status(format!("{} - AND RE-READ FAILED: {e}", report.summary()));
            }
        }
        Some(report)
    }

    /// Re-list the current directory in place (not `load`:
    /// no navigation, history untouched). Checks on entries
    /// no longer visible are pruned, so an action can never
    /// target something off-screen. `select_name` selects
    /// that entry when it is present in the refreshed
    /// listing; otherwise the cursor clamps into it.
    fn refresh(&mut self, select_name: Option<&str>) -> Result<(), String> {
        let entries = list_dir(&self.cwd, self.show_hidden)
            .map_err(|e| format!("{}: {e}", self.cwd.display()))?;
        self.entries = entries;
        let visible: HashSet<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
        self.checked.retain(|name| visible.contains(name.as_str()));
        if self.entries.is_empty() {
            self.selected = 0;
            self.scroll = 0;
        } else if let Some(i) =
            select_name.and_then(|name| self.entries.iter().position(|e| e.name == name))
        {
            self.selected = i;
            self.ensure_visible();
        } else {
            self.selected = self.selected.min(self.entries.len() - 1);
            self.ensure_visible();
        }
        Ok(())
    }

    // -- clipboard ----------------------------------------------

    /// The internal clipboard, if anything was copied/cut.
    pub fn clipboard(&self) -> Option<&Clipboard> {
        self.clipboard.as_ref()
    }

    /// Can Copy/Cut act? Checked items, or a cursor row.
    pub fn can_copy(&self) -> bool {
        self.checked_count() > 0 || self.selected_entry().is_some()
    }

    /// Can Paste act? The clipboard holds something.
    pub fn can_paste(&self) -> bool {
        self.clipboard.as_ref().is_some_and(|c| !c.items.is_empty())
    }

    /// Can Rename act? Exactly one checked item, or no
    /// checks and a cursor row. Several checks disable it —
    /// rename is a single-item operation.
    pub fn can_rename(&self) -> bool {
        match self.checked_count() {
            1 => true,
            0 => self.selected_entry().is_some(),
            _ => false,
        }
    }

    /// Copy (or cut) the checked items — or the cursor row
    /// when nothing is checked — into the internal clipboard,
    /// replacing whatever it held. The clipboard survives
    /// navigation; the checked set still clears on navigation
    /// as before. Returns false with a status note when there
    /// is nothing to take.
    pub fn copy_selection(&mut self, mode: ClipboardMode) -> bool {
        let items: Vec<ClipboardItem> = if self.checked.is_empty() {
            match self.selected_entry() {
                Some(e) => vec![ClipboardItem {
                    name: e.name.clone(),
                    // From the canonical cwd, not `e.path`:
                    // the listing may have been read through a
                    // symlinked parent, and paste compares
                    // this path against the canonical cwd.
                    path: self.cwd.join(&e.name),
                }],
                None => Vec::new(),
            }
        } else {
            self.entries
                .iter()
                .filter(|e| self.checked.contains(&e.name))
                .map(|e| ClipboardItem {
                    name: e.name.clone(),
                    path: self.cwd.join(&e.name),
                })
                .collect()
        };
        if items.is_empty() {
            self.set_status(match mode {
                ClipboardMode::Copy => "NOTHING TO COPY",
                ClipboardMode::Cut => "NOTHING TO CUT",
            });
            return false;
        }
        let n = items.len();
        self.clipboard = Some(Clipboard {
            mode,
            items,
            source_dir: self.cwd.clone(),
        });
        self.set_status(format!(
            "{n} ITEM{} {} - CTRL+V TO PASTE",
            if n == 1 { "" } else { "S" },
            match mode {
                ClipboardMode::Copy => "COPIED",
                ClipboardMode::Cut => "CUT",
            }
        ));
        true
    }

    /// Paste the clipboard into the current directory. Copy
    /// is recursive (symlinks recreated as links); cut moves
    /// (rename, copy+delete across filesystems). Existing
    /// names are never overwritten — the pasted item is
    /// auto-suffixed (`name copy`, `name copy 2`, …) and the
    /// report names the final names. Refused per item, with
    /// the reason named: a directory pasted into itself or
    /// its own subdirectory, a vanished source, an
    /// uncopyable type. Cut-pasting into the directory the
    /// items were cut from is refused whole, clipboard kept,
    /// so the operator can navigate elsewhere and paste there.
    /// Afterwards the listing refreshes, checks clear, and
    /// the first pasted item is selected. Copy keeps the
    /// clipboard (paste again elsewhere); cut clears the
    /// items that moved and keeps the failures.
    pub fn paste(&mut self) -> Option<PasteReport> {
        let Some(clipboard) = self.clipboard.clone() else {
            self.set_status("CLIPBOARD IS EMPTY");
            return None;
        };
        if clipboard.mode == ClipboardMode::Cut && self.cwd == clipboard.source_dir {
            self.set_status("CANNOT PASTE INTO THE FOLDER IT WAS CUT FROM");
            return None;
        }
        let mut report = PasteReport {
            pasted: Vec::new(),
            failed: Vec::new(),
        };
        let mut remaining: Vec<ClipboardItem> = Vec::new();
        for item in &clipboard.items {
            match paste_one(item, &self.cwd, clipboard.mode) {
                Ok(final_name) => report.pasted.push(final_name),
                Err(reason) => {
                    report.failed.push((item.name.clone(), reason));
                    if clipboard.mode == ClipboardMode::Cut {
                        remaining.push(item.clone());
                    }
                }
            }
        }
        if clipboard.mode == ClipboardMode::Cut {
            self.clipboard = if remaining.is_empty() {
                None
            } else {
                Some(Clipboard {
                    items: remaining,
                    ..clipboard
                })
            };
        }
        self.checked.clear();
        let select = report.pasted.first().cloned();
        match self.refresh(select.as_deref()) {
            Ok(()) => self.set_status(report.summary()),
            Err(e) => {
                self.set_status(format!("{} - AND RE-READ FAILED: {e}", report.summary()));
            }
        }
        Some(report)
    }

    // -- rename / new folder ------------------------------------

    /// The rename/new-folder prompt in progress, if any.
    pub fn edit_state(&self) -> Option<&EditState> {
        self.edit.as_ref()
    }

    /// Open the rename prompt for the single checked item, or
    /// the cursor row when nothing is checked. The current
    /// name starts selected: typing replaces it, arrow keys
    /// edit in place. Returns false with a status note when
    /// there is no target or several items are checked.
    pub fn begin_rename(&mut self) -> bool {
        let target = if self.checked.len() == 1 {
            self.checked.iter().next().cloned()
        } else if self.checked.is_empty() {
            self.selected_entry().map(|e| e.name.clone())
        } else {
            None
        };
        let Some(name) = target else {
            self.set_status(if self.checked.len() > 1 {
                "RENAME WORKS ON ONE ITEM"
            } else {
                "NOTHING TO RENAME"
            });
            return false;
        };
        self.edit = Some(EditState {
            cursor: name.len(),
            text: name.clone(),
            kind: EditKind::Rename { original: name },
            fresh: true,
        });
        true
    }

    /// Open the new-folder prompt, prefilled `new folder`
    /// and selected: typing replaces it, Enter as-is creates
    /// a folder with that name.
    pub fn begin_new_folder(&mut self) {
        let text = "new folder".to_string();
        self.edit = Some(EditState {
            cursor: text.len(),
            text,
            kind: EditKind::NewFolder,
            fresh: true,
        });
    }

    /// Type a character into the prompt. While the prefill
    /// is still selected (`fresh`), the first character
    /// replaces it whole.
    pub fn edit_insert(&mut self, c: char) {
        if let Some(edit) = &mut self.edit {
            if edit.fresh {
                edit.text.clear();
                edit.cursor = 0;
                edit.fresh = false;
            }
            edit.text.insert(edit.cursor, c);
            edit.cursor += c.len_utf8();
        }
    }

    /// Backspace in the prompt: clears a still-selected
    /// prefill, else deletes the character before the cursor.
    pub fn edit_backspace(&mut self) {
        if let Some(edit) = &mut self.edit {
            if edit.fresh {
                edit.text.clear();
                edit.cursor = 0;
                edit.fresh = false;
            } else if edit.cursor > 0 {
                let prev = prev_char_boundary(&edit.text, edit.cursor);
                edit.text.drain(prev..edit.cursor);
                edit.cursor = prev;
            }
        }
    }

    /// Delete in the prompt: clears a still-selected prefill,
    /// else deletes the character at the cursor.
    pub fn edit_delete_char(&mut self) {
        if let Some(edit) = &mut self.edit {
            if edit.fresh {
                edit.text.clear();
                edit.cursor = 0;
                edit.fresh = false;
            } else if edit.cursor < edit.text.len() {
                let next = next_char_boundary(&edit.text, edit.cursor);
                edit.text.drain(edit.cursor..next);
            }
        }
    }

    /// Move the prompt cursor by `delta` characters (Left /
    /// Right arrows), clamping at the ends. Drops the
    /// prefill selection — from here on, typing edits in
    /// place.
    pub fn edit_move_cursor(&mut self, delta: i32) {
        if let Some(edit) = &mut self.edit {
            edit.fresh = false;
            if delta < 0 {
                for _ in 0..delta.unsigned_abs() {
                    edit.cursor = prev_char_boundary(&edit.text, edit.cursor);
                }
            } else {
                for _ in 0..delta {
                    edit.cursor = next_char_boundary(&edit.text, edit.cursor);
                }
            }
        }
    }

    pub fn edit_cursor_home(&mut self) {
        if let Some(edit) = &mut self.edit {
            edit.fresh = false;
            edit.cursor = 0;
        }
    }

    pub fn edit_cursor_end(&mut self) {
        if let Some(edit) = &mut self.edit {
            edit.fresh = false;
            edit.cursor = edit.text.len();
        }
    }

    /// Confirm the prompt (Enter / OK button). A name that
    /// is empty, contains `/`, is `.`/`..`, or already
    /// exists is refused with the reason in the status line
    /// and the prompt stays open so the name can be fixed —
    /// nothing is created or renamed. Success closes the
    /// prompt, refreshes the listing, and selects the
    /// result. Renaming to the same name is an honest no-op.
    /// Returns true when the prompt closed.
    pub fn confirm_edit(&mut self) -> bool {
        let Some(edit) = self.edit.clone() else {
            return false;
        };
        if let Err(reason) = validate_name(&edit.text) {
            self.set_status(reason);
            return false;
        }
        match &edit.kind {
            EditKind::Rename { original } => {
                if edit.text == *original {
                    self.edit = None;
                    self.set_status("NAME UNCHANGED");
                    return true;
                }
                let dest = self.cwd.join(&edit.text);
                if std::fs::symlink_metadata(&dest).is_ok() {
                    self.set_status(format!("NAME ALREADY EXISTS: {}", edit.text));
                    return false;
                }
                match std::fs::rename(self.cwd.join(original), &dest) {
                    Ok(()) => {
                        self.edit = None;
                        // Keep checks and the clipboard
                        // pointing at the renamed item.
                        if self.checked.remove(original) {
                            self.checked.insert(edit.text.clone());
                        }
                        if let Some(clipboard) = &mut self.clipboard {
                            for item in &mut clipboard.items {
                                if item.path == self.cwd.join(original) {
                                    item.path = dest.clone();
                                    item.name = edit.text.clone();
                                }
                            }
                        }
                        let done = format!("RENAMED {original} TO {}", edit.text);
                        match self.refresh(Some(&edit.text)) {
                            Ok(()) => self.set_status(done),
                            Err(e) => {
                                self.set_status(format!("{done} - AND RE-READ FAILED: {e}"));
                            }
                        }
                        true
                    }
                    Err(e) => {
                        self.set_status(format!("CANNOT RENAME {original}: {e}"));
                        false
                    }
                }
            }
            EditKind::NewFolder => {
                let dest = self.cwd.join(&edit.text);
                if std::fs::symlink_metadata(&dest).is_ok() {
                    self.set_status(format!("NAME ALREADY EXISTS: {}", edit.text));
                    return false;
                }
                match std::fs::create_dir(&dest) {
                    Ok(()) => {
                        self.edit = None;
                        let done = format!("CREATED FOLDER {}", edit.text);
                        match self.refresh(Some(&edit.text)) {
                            Ok(()) => self.set_status(done),
                            Err(e) => {
                                self.set_status(format!("{done} - AND RE-READ FAILED: {e}"));
                            }
                        }
                        true
                    }
                    Err(e) => {
                        self.set_status(format!("CANNOT CREATE FOLDER: {e}"));
                        false
                    }
                }
            }
        }
    }

    /// Cancel the prompt (Esc / Cancel button). Nothing is
    /// created or renamed.
    pub fn cancel_edit(&mut self) {
        if let Some(edit) = self.edit.take() {
            self.set_status(match edit.kind {
                EditKind::Rename { .. } => "RENAME CANCELLED",
                EditKind::NewFolder => "NEW FOLDER CANCELLED",
            });
        }
    }
}

/// Is `name` usable as a single directory-entry name?
/// Empty (or all-whitespace), containing `/`, or `.`/`..`
/// are refused with the reason. Whether the name is already
/// taken is checked separately by the caller.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        Err("NAME IS EMPTY".to_string())
    } else if name.contains('/') {
        Err("NAME CANNOT CONTAIN /".to_string())
    } else if name == "." || name == ".." {
        Err("NAME CANNOT BE . OR ..".to_string())
    } else if name.contains('\0') {
        Err("NAME CONTAINS AN INVALID CHARACTER".to_string())
    } else {
        Ok(())
    }
}

/// `name` if it is free in `dir`, else `name copy`,
/// `name copy 2`, … — paste never overwrites. The suffix
/// goes on the whole name (`file.txt` becomes
/// `file.txt copy`), so files, directories, and dotfiles
/// all follow the same rule.
pub fn unique_name(dir: &Path, name: &str) -> String {
    if std::fs::symlink_metadata(dir.join(name)).is_err() {
        return name.to_string();
    }
    let first = format!("{name} copy");
    if std::fs::symlink_metadata(dir.join(&first)).is_err() {
        return first;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{name} copy {n}");
        if std::fs::symlink_metadata(dir.join(&candidate)).is_err() {
            return candidate;
        }
        n += 1;
    }
}

/// Paste one clipboard item into `dest_dir`; returns the
/// final name used (after conflict suffixing).
fn paste_one(item: &ClipboardItem, dest_dir: &Path, mode: ClipboardMode) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(&item.path).map_err(|_| "SOURCE GONE".to_string())?;
    if !meta.file_type().is_symlink() && meta.is_dir() {
        // A real directory cannot go into itself or below
        // itself (the copy would recurse into its own
        // output). Both paths are canonical — `dest_dir` is
        // the browser's cwd, the item path was built from
        // the canonical cwd at copy time — so the prefix
        // check is sound. A symlink to a directory copies
        // as a link, so it needs no such check.
        if dest_dir == item.path || dest_dir.starts_with(&item.path) {
            return Err("CANNOT PASTE A FOLDER INTO ITSELF".to_string());
        }
    }
    let final_name = unique_name(dest_dir, &item.name);
    let dest = dest_dir.join(&final_name);
    match mode {
        ClipboardMode::Copy => copy_item(&item.path, &dest)?,
        ClipboardMode::Cut => move_item(&item.path, &dest)?,
    }
    Ok(final_name)
}

/// Copy `src` to `dest` (which must not exist): files copy
/// contents and permissions, directories copy recursively,
/// symlinks are recreated as links (the target is never
/// followed or touched). Anything else (fifo, socket,
/// device) is refused. A failure part-way through a
/// directory leaves the partial copy in place — like `cp` —
/// and the error names the child that failed.
fn copy_item(src: &Path, dest: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(src).map_err(|e| format!("{e}"))?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src).map_err(|e| format!("{e}"))?;
        std::os::unix::fs::symlink(&target, dest).map_err(|e| format!("{e}"))
    } else if meta.is_dir() {
        std::fs::create_dir(dest).map_err(|e| format!("{e}"))?;
        for child in std::fs::read_dir(src).map_err(|e| format!("{e}"))? {
            let child = child.map_err(|e| format!("{e}"))?;
            let name = child.file_name();
            copy_item(&child.path(), &dest.join(&name))
                .map_err(|e| format!("{}: {e}", name.to_string_lossy()))?;
        }
        // Permissions last: a read-only source directory
        // must not block copying its children in. Best
        // effort — the contents are what matter.
        let _ = std::fs::set_permissions(dest, meta.permissions());
        Ok(())
    } else if meta.is_file() {
        std::fs::copy(src, dest)
            .map(|_| ())
            .map_err(|e| format!("{e}"))
    } else {
        Err("CANNOT COPY THIS TYPE".to_string())
    }
}

/// Move `src` to `dest` (which must not exist): rename when
/// possible; across filesystems rename fails with EXDEV, so
/// fall back to a recursive copy and then remove the
/// source. If the copy lands but the source cannot be
/// removed, that is reported, not hidden.
fn move_item(src: &Path, dest: &Path) -> Result<(), String> {
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_item(src, dest)?;
            remove_item(src).map_err(|e| format!("COPIED BUT SOURCE NOT REMOVED: {e}"))
        }
        Err(e) => Err(format!("{e}")),
    }
}

/// Remove a file, symlink, or whole directory tree — the
/// cut-paste fallback's second half. Unlike user-facing
/// delete this is recursive: the copy already landed, and
/// leaving the source behind would duplicate, not move.
fn remove_item(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{e}"))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
    .map_err(|e| format!("{e}"))
}

/// The char boundary before byte index `i` in `text`
/// (0 when already at the start).
fn prev_char_boundary(text: &str, i: usize) -> usize {
    text[..i]
        .char_indices()
        .next_back()
        .map(|(j, _)| j)
        .unwrap_or(0)
}

/// The char boundary after byte index `i` in `text`
/// (`text.len()` when already at the end).
fn next_char_boundary(text: &str, i: usize) -> usize {
    text[i..]
        .chars()
        .next()
        .map(|c| i + c.len_utf8())
        .unwrap_or(text.len())
}

/// Is `path` a directory with anything inside it? An
/// unreadable directory counts as non-empty: refusing is the
/// safe answer when we cannot prove it is empty.
fn dir_is_nonempty(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut it) => it.next().is_some(),
        Err(_) => true,
    }
}

/// Delete one planned item. The kind is re-derived from the
/// filesystem at execution time (the plan is a snapshot; the
/// directory may have changed under the confirmation):
/// symlinks and files unlink, real directories remove only
/// when empty.
fn delete_one(item: &DeleteItem) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(&item.path).map_err(|e| format!("{e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        std::fs::remove_file(&item.path).map_err(|e| format!("{e}"))
    } else if dir_is_nonempty(&item.path) {
        Err("NOT EMPTY - REFUSED".to_string())
    } else {
        std::fs::remove_dir(&item.path).map_err(|e| format!("{e}"))
    }
}

/// The status-line info for a file: `NAME - 1.5 KB - MODIFIED
/// 2026-12-12 01:19 UTC`. A broken symlink says so instead of
/// pretending to have a size.
pub fn file_info(entry: &Entry) -> String {
    let mut parts = vec![entry.name.clone()];
    match entry.kind {
        EntryKind::Symlink if entry.size.is_none() => {
            parts.push("BROKEN SYMLINK".to_string());
        }
        _ => {
            if let Some(size) = entry.size {
                parts.push(human_size(size));
            }
        }
    }
    if let Some(modified) = entry.modified {
        if let Some(when) = format_time_utc(modified) {
            parts.push(format!("MODIFIED {when} UTC"));
        }
    }
    parts.join(" - ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A fresh temp directory for one test, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir()
                .join(format!("rust-files-test-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn dir(&self, name: &str) -> PathBuf {
            let p = self.0.join(name);
            std::fs::create_dir_all(&p).unwrap();
            p
        }

        fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, contents).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn listing_is_dirs_first_then_alphabetical() {
        let t = TempDir::new("order");
        t.file("banana.txt", b"x");
        t.dir("Zebra");
        t.file("Apple.txt", b"xx");
        t.dir("apple-dir");
        t.file("cherry", b"xxx");
        let entries = list_dir(&t.0, false).unwrap();
        assert_eq!(
            names(&entries),
            ["apple-dir", "Zebra", "Apple.txt", "banana.txt", "cherry"]
        );
        assert_eq!(entries[0].kind, EntryKind::Dir);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].size, None);
        assert_eq!(entries[2].kind, EntryKind::File);
        assert_eq!(entries[2].size, Some(2));
    }

    #[test]
    fn hidden_entries_toggle() {
        let t = TempDir::new("hidden");
        t.file("visible.txt", b"x");
        t.file(".hidden", b"x");
        t.dir(".hdir");
        assert_eq!(names(&list_dir(&t.0, false).unwrap()), ["visible.txt"]);
        assert_eq!(
            names(&list_dir(&t.0, true).unwrap()),
            [".hdir", ".hidden", "visible.txt"]
        );

        let mut b = Browser::new(&t.0);
        assert_eq!(names(&b.entries), ["visible.txt"]);
        b.toggle_hidden();
        assert!(b.show_hidden);
        assert_eq!(names(&b.entries), [".hdir", ".hidden", "visible.txt"]);
        // Selection stays on the same entry across the toggle.
        assert_eq!(b.selected_entry().unwrap().name, "visible.txt");
        b.toggle_hidden();
        assert_eq!(names(&b.entries), ["visible.txt"]);
        assert_eq!(b.selected_entry().unwrap().name, "visible.txt");
    }

    #[test]
    fn symlinks_mark_and_follow() {
        let t = TempDir::new("links");
        let target_dir = t.dir("real-dir");
        t.file("real.txt", b"12345");
        std::os::unix::fs::symlink(&target_dir, t.0.join("link-dir")).unwrap();
        std::os::unix::fs::symlink(t.0.join("real.txt"), t.0.join("link-file")).unwrap();
        std::os::unix::fs::symlink(t.0.join("gone"), t.0.join("link-broken")).unwrap();
        let entries = list_dir(&t.0, false).unwrap();
        // Dirs first: link-dir (symlink to a dir) sorts with
        // the directories, before real-dir alphabetically.
        assert_eq!(
            names(&entries),
            [
                "link-dir",
                "real-dir",
                "link-broken",
                "link-file",
                "real.txt"
            ]
        );
        let link_dir = &entries[0];
        assert_eq!(link_dir.kind, EntryKind::Symlink);
        assert!(link_dir.is_dir);
        let link_file = entries.iter().find(|e| e.name == "link-file").unwrap();
        assert_eq!(link_file.kind, EntryKind::Symlink);
        assert!(!link_file.is_dir);
        assert_eq!(link_file.size, Some(5));
        let broken = entries.iter().find(|e| e.name == "link-broken").unwrap();
        assert!(!broken.is_dir);
        assert!(file_info(broken).contains("BROKEN SYMLINK") || broken.size.is_some());

        // Enter on the symlink-to-dir navigates into the target.
        let mut b = Browser::new(&t.0);
        assert_eq!(b.selected_entry().unwrap().name, "link-dir");
        match b.open_selected() {
            OpenOutcome::Navigated(p) => {
                assert_eq!(p, std::fs::canonicalize(&target_dir).unwrap());
            }
            other => panic!("expected navigation, got {other:?}"),
        }
    }

    #[test]
    fn navigation_clamps_and_jumps() {
        let t = TempDir::new("nav");
        for i in 0..5 {
            t.file(&format!("f{i}.txt"), b"x");
        }
        let mut b = Browser::new(&t.0);
        b.set_viewport(2);
        assert_eq!(b.selected, 0);
        b.move_up(); // clamps, no wrap
        assert_eq!(b.selected, 0);
        b.move_down();
        b.move_down();
        assert_eq!(b.selected, 2);
        // The scroll window followed the selection.
        assert_eq!(b.scroll, 1);
        b.select_last();
        assert_eq!(b.selected, 4);
        assert_eq!(b.scroll, 3);
        b.move_down(); // clamps at the bottom
        assert_eq!(b.selected, 4);
        b.select_first();
        assert_eq!((b.selected, b.scroll), (0, 0));
        b.move_by(10);
        assert_eq!(b.selected, 4);
        b.move_by(-10);
        assert_eq!(b.selected, 0);
        // Wheel scrolling moves the list, not the selection.
        b.scroll_by(2);
        assert_eq!((b.selected, b.scroll), (0, 2));
        b.scroll_by(99);
        assert_eq!(b.scroll, 3); // clamped to len - viewport
        b.scroll_by(-99);
        assert_eq!(b.scroll, 0);
        // Pointer selection.
        assert!(b.select(3));
        assert_eq!(b.selected, 3);
        assert!(!b.select(3));
        assert!(!b.select(99));
    }

    #[test]
    fn open_dir_parent_and_file_info() {
        let t = TempDir::new("open");
        let sub = t.dir("sub");
        std::fs::write(sub.join("inside.txt"), b"hello").unwrap();
        t.file("top.txt", b"hi");
        let mut b = Browser::new(&t.0);
        assert_eq!(names(&b.entries), ["sub", "top.txt"]);
        // Enter on the directory navigates in.
        assert!(matches!(b.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(names(&b.entries), ["inside.txt"]);
        // Enter on the file shows info, does not navigate.
        match b.open_selected() {
            OpenOutcome::Info(info) => {
                assert!(info.contains("inside.txt"), "{info}");
                assert!(info.contains("5 B"), "{info}");
                assert!(info.contains("MODIFIED"), "{info}");
            }
            other => panic!("expected info, got {other:?}"),
        }
        assert_eq!(b.cwd, std::fs::canonicalize(&sub).unwrap());
        // Backspace path: parent, selecting where we came from.
        assert!(b.go_parent().is_some());
        assert_eq!(names(&b.entries), ["sub", "top.txt"]);
        assert_eq!(b.selected_entry().unwrap().name, "sub");
    }

    #[test]
    fn parent_at_root_stays() {
        let mut b = Browser::new(Path::new("/"));
        assert_eq!(b.cwd, PathBuf::from("/"));
        assert!(b.go_parent().is_none());
        assert_eq!(b.status, "ALREADY AT /");
    }

    #[test]
    fn missing_start_falls_back_to_root() {
        let b = Browser::new(Path::new("/definitely/not/a/real/path"));
        assert_eq!(b.cwd, PathBuf::from("/"));
        assert!(b.status.contains("SHOWING /"), "{}", b.status);
        // A file as the start directory falls back too.
        let t = TempDir::new("filestart");
        let f = t.file("plain.txt", b"x");
        let b = Browser::new(&f);
        assert_eq!(b.cwd, PathBuf::from("/"));
        assert!(b.status.contains("SHOWING /"), "{}", b.status);
    }

    #[test]
    fn vanished_directory_open_errors_and_stays() {
        let t = TempDir::new("vanish");
        let sub = t.dir("sub");
        t.file("keep.txt", b"x");
        let mut b = Browser::new(&t.0);
        assert_eq!(b.selected_entry().unwrap().name, "sub");
        // The directory vanishes between listing and Enter.
        std::fs::remove_dir_all(&sub).unwrap();
        match b.open_selected() {
            OpenOutcome::Error(msg) => assert!(msg.contains("CANNOT OPEN"), "{msg}"),
            other => panic!("expected error, got {other:?}"),
        }
        // Still in the original directory, listing intact.
        assert_eq!(b.cwd, std::fs::canonicalize(&t.0).unwrap());
        assert_eq!(names(&b.entries), ["sub", "keep.txt"]);
        assert!(b.status.contains("CANNOT OPEN"));
    }

    #[test]
    fn unreadable_directory_is_an_error_not_a_crash() {
        // A regular file where a directory is expected: the
        // read fails the same way a permission-denied read
        // does (this test process may run as root, where chmod
        // 000 would not actually deny anything).
        let t = TempDir::new("notdir");
        let f = t.file("plain.txt", b"x");
        assert!(list_dir(&f, false).is_err());
        assert!(list_dir(Path::new("/definitely/not/here"), false).is_err());
    }

    #[test]
    fn empty_directory_opens_to_nothing() {
        let t = TempDir::new("empty");
        let mut b = Browser::new(&t.0);
        assert!(b.entries.is_empty());
        assert_eq!(b.open_selected(), OpenOutcome::Empty);
        b.move_down();
        b.move_up();
        b.select_last();
        assert_eq!(b.selected, 0);
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1024 * 1024), "1 MB");
        assert_eq!(human_size(5 * 1024 * 1024 + 512 * 1024), "5.5 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3 GB");
    }

    #[test]
    fn utc_time_formatting() {
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(format_time_utc(epoch).unwrap(), "1970-01-01 00:00");
        // 2026-12-12 01:19:00 UTC.
        let t = epoch + std::time::Duration::from_secs(1_797_038_340);
        assert_eq!(format_time_utc(t).unwrap(), "2026-12-12 01:19");
    }

    #[test]
    fn history_back_forward_round_trip() {
        let t = TempDir::new("hist");
        let a = t.dir("a");
        std::fs::create_dir_all(a.join("b")).unwrap();
        let root = std::fs::canonicalize(&t.0).unwrap();
        let a = std::fs::canonicalize(&a).unwrap();
        let b = std::fs::canonicalize(a.join("b")).unwrap();
        let mut br = Browser::new(&t.0);
        assert!(!br.can_back() && !br.can_forward() && br.can_up());
        // root -> a -> b.
        assert_eq!(br.selected_entry().unwrap().name, "a");
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(br.cwd, a);
        assert!(br.can_back() && !br.can_forward());
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(br.cwd, b);
        // Back to a: the directory we came from (b) is selected.
        assert_eq!(br.go_back(), Some(a.clone()));
        assert_eq!(br.selected_entry().unwrap().name, "b");
        assert!(br.can_back() && br.can_forward());
        // Back to root, selecting a.
        assert_eq!(br.go_back(), Some(root.clone()));
        assert_eq!(br.selected_entry().unwrap().name, "a");
        assert!(!br.can_back() && br.can_forward());
        assert_eq!(br.go_back(), None);
        // Forward twice returns to b.
        assert_eq!(br.go_forward(), Some(a.clone()));
        assert_eq!(br.go_forward(), Some(b.clone()));
        assert!(!br.can_forward());
        assert_eq!(br.go_forward(), None);
    }

    #[test]
    fn history_parent_nav_records_and_fresh_nav_clears_forward() {
        let t = TempDir::new("hist2");
        let a = t.dir("a");
        let root = std::fs::canonicalize(&t.0).unwrap();
        let a = std::fs::canonicalize(&a).unwrap();
        let mut br = Browser::new(&t.0);
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(br.cwd, a);
        // Parent navigation records history too: Back from
        // root returns into a.
        assert_eq!(br.go_parent(), Some(root.clone()));
        assert!(br.can_back() && !br.can_forward());
        assert_eq!(br.go_back(), Some(a.clone()));
        assert!(br.can_forward());
        // A fresh navigation clears the forward stack.
        assert_eq!(br.go_parent(), Some(root.clone()));
        assert!(!br.can_forward(), "fresh nav must clear forward");
        assert!(br.can_back());
    }

    #[test]
    fn history_vanished_entry_errors_and_is_discarded() {
        let t = TempDir::new("hist3");
        let a = t.dir("a");
        std::fs::create_dir_all(a.join("b")).unwrap();
        let root = std::fs::canonicalize(&t.0).unwrap();
        let a = std::fs::canonicalize(&a).unwrap();
        let mut br = Browser::new(&t.0);
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_))); // a
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_))); // b
        assert_eq!(br.go_back(), Some(a.clone()));
        // Root vanishes from under the back stack: rename the
        // whole tree away, then Back must error, stay in a,
        // and discard the dead entry.
        let moved = t.0.with_file_name(format!(
            "rust-files-test-hist3-moved-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&moved);
        std::fs::rename(&t.0, &moved).unwrap();
        // cwd `a` also moved, but the listing is already loaded;
        // the back target (root) no longer exists.
        assert_eq!(br.go_back(), None);
        assert!(br.status.contains("CANNOT OPEN"), "{}", br.status);
        assert_eq!(br.cwd, a);
        assert!(!br.can_back(), "dead entry discarded");
        assert!(br.can_forward(), "forward stack untouched");
        let _ = std::fs::remove_dir_all(&moved);
        let _ = root;
    }

    #[test]
    fn checked_selection_toggle_extend_all_and_clear_on_nav() {
        let t = TempDir::new("check");
        let sub = t.dir("sub");
        std::fs::write(sub.join("x.txt"), b"x").unwrap();
        t.file("a.txt", b"a");
        t.file("b.txt", b"b");
        t.file("c.txt", b"c");
        let mut br = Browser::new(&t.0);
        assert_eq!(names(&br.entries), ["sub", "a.txt", "b.txt", "c.txt"]);
        // Space toggles the cursor row (sub).
        assert_eq!(br.toggle_checked(), 1);
        assert!(br.is_checked("sub"));
        assert_eq!(br.toggle_checked(), 0);
        // Shift+Down checks current and next, extending.
        br.move_down(); // a.txt
        br.extend_checked(1); // checks a.txt, moves to b.txt, checks it
        assert_eq!(br.selected_entry().unwrap().name, "b.txt");
        assert!(br.is_checked("a.txt") && br.is_checked("b.txt"));
        br.extend_checked(1); // c.txt too
        assert_eq!(br.checked_count(), 3);
        br.extend_checked(1); // clamped at the bottom, still 3
        assert_eq!(br.checked_count(), 3);
        // Ctrl+A checks everything visible.
        br.check_all();
        assert_eq!(br.checked_count(), 4);
        // Navigation clears the checked set: no stale deletes.
        br.select_first();
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(br.checked_count(), 0);
        // And Back clears it too.
        br.check_all();
        assert_eq!(br.checked_count(), 1);
        assert!(br.go_back().is_some());
        assert_eq!(br.checked_count(), 0);
    }

    #[test]
    fn delete_plan_confirm_and_cancel() {
        let t = TempDir::new("del");
        t.file("a.txt", b"a");
        t.file("b.txt", b"b");
        t.file("keep.txt", b"k");
        let mut br = Browser::new(&t.0);
        // Nothing checked: no plan, honest status.
        assert!(!br.begin_delete());
        assert!(br.pending_delete().is_none());
        assert!(br.status.contains("NOTHING SELECTED"));
        // Check a.txt and b.txt.
        br.toggle_checked();
        br.move_down();
        br.toggle_checked();
        assert!(br.begin_delete());
        let plan = br.pending_delete().unwrap();
        let planned: Vec<&str> = plan.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(planned, ["a.txt", "b.txt"]);
        assert_eq!(plan.attempt_count(), 2);
        // Cancel deletes nothing and keeps the checks.
        br.cancel_delete();
        assert!(br.pending_delete().is_none());
        assert_eq!(br.checked_count(), 2);
        assert!(t.0.join("a.txt").exists() && t.0.join("b.txt").exists());
        // Confirm deletes exactly the checked files.
        assert!(br.begin_delete());
        let report = br.confirm_delete().unwrap();
        assert_eq!(report.deleted, ["a.txt", "b.txt"]);
        assert!(report.failed.is_empty());
        assert_eq!(report.summary(), "DELETED 2 ITEMS");
        assert!(!t.0.join("a.txt").exists() && !t.0.join("b.txt").exists());
        assert!(t.0.join("keep.txt").exists());
        assert_eq!(names(&br.entries), ["keep.txt"]);
        assert_eq!(br.checked_count(), 0);
        assert_eq!(br.status, "DELETED 2 ITEMS");
        assert_eq!(br.selected, 0);
    }

    #[test]
    fn delete_refuses_nonempty_dir_and_reports_partial_failure() {
        let t = TempDir::new("del2");
        let full = t.dir("full");
        std::fs::write(full.join("inside.txt"), b"x").unwrap();
        t.dir("empty");
        t.file("gone.txt", b"g");
        t.file("real.txt", b"r");
        let mut br = Browser::new(&t.0);
        assert_eq!(
            names(&br.entries),
            ["empty", "full", "gone.txt", "real.txt"]
        );
        br.check_all();
        assert!(br.begin_delete());
        let plan = br.pending_delete().unwrap();
        let full_item = plan.items.iter().find(|i| i.name == "full").unwrap();
        assert!(
            full_item.refusal.as_deref().unwrap().contains("NOT EMPTY"),
            "{full_item:?}"
        );
        assert_eq!(plan.attempt_count(), 3);
        // gone.txt vanishes between plan and confirm.
        std::fs::remove_file(t.0.join("gone.txt")).unwrap();
        let report = br.confirm_delete().unwrap();
        assert_eq!(report.deleted, ["empty", "real.txt"]);
        assert_eq!(report.failed.len(), 2);
        assert_eq!(report.failed[0].0, "full");
        assert!(report.failed[0].1.contains("NOT EMPTY"));
        assert_eq!(report.failed[1].0, "gone.txt");
        assert!(report.summary().starts_with("DELETED 2, FAILED 2: full"));
        // The non-empty directory and its contents survive.
        assert!(full.join("inside.txt").exists());
        assert_eq!(names(&br.entries), ["full"]);
        // The failed item that is still visible stays checked.
        assert!(br.is_checked("full"));
        assert_eq!(br.checked_count(), 1);
    }

    #[test]
    fn delete_symlink_unlinks_link_not_target() {
        let t = TempDir::new("del3");
        let target = t.dir("target");
        std::fs::write(target.join("precious.txt"), b"p").unwrap();
        std::os::unix::fs::symlink(&target, t.0.join("link")).unwrap();
        let mut br = Browser::new(&t.0);
        // link (symlink to dir) sorts with dirs, before target.
        assert_eq!(names(&br.entries), ["link", "target"]);
        br.toggle_checked();
        assert!(br.begin_delete());
        let report = br.confirm_delete().unwrap();
        assert_eq!(report.deleted, ["link"]);
        assert!(target.join("precious.txt").exists());
        assert_eq!(names(&br.entries), ["target"]);
    }

    #[test]
    fn unique_name_suffixes_on_conflict() {
        let t = TempDir::new("uniq");
        // Free name: unchanged.
        assert_eq!(unique_name(&t.0, "a.txt"), "a.txt");
        t.file("a.txt", b"a");
        // Taken: " copy" on the whole name, extension included.
        assert_eq!(unique_name(&t.0, "a.txt"), "a.txt copy");
        t.file("a.txt copy", b"a");
        assert_eq!(unique_name(&t.0, "a.txt"), "a.txt copy 2");
        t.file("a.txt copy 2", b"a");
        assert_eq!(unique_name(&t.0, "a.txt"), "a.txt copy 3");
        // Directories and dotfiles follow the same rule; a
        // broken symlink still counts as taken.
        t.dir("docs");
        assert_eq!(unique_name(&t.0, "docs"), "docs copy");
        std::os::unix::fs::symlink(t.0.join("gone"), t.0.join(".hidden")).unwrap();
        assert_eq!(unique_name(&t.0, ".hidden"), ".hidden copy");
    }

    #[test]
    fn validate_name_rules() {
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("/abs").is_err());
        assert!(validate_name(".").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name("notes.txt").is_ok());
        assert!(validate_name(".hidden").is_ok());
        assert!(validate_name("my file").is_ok());
        assert!(validate_name("UPPER.TXT").is_ok());
        assert!(validate_name("...").is_ok());
    }

    #[test]
    fn copy_paste_file_dir_and_symlink_recursive() {
        let t = TempDir::new("cp1");
        let src = t.dir("src");
        let dst = t.dir("dst");
        std::fs::create_dir_all(src.join("tree/nested")).unwrap();
        std::fs::write(src.join("tree/nested/deep.txt"), b"deep").unwrap();
        std::fs::write(src.join("tree/top.txt"), b"top").unwrap();
        std::fs::write(src.join("plain.txt"), b"plain").unwrap();
        std::os::unix::fs::symlink(src.join("plain.txt"), src.join("link")).unwrap();

        let mut br = Browser::new(&src);
        assert_eq!(names(&br.entries), ["tree", "link", "plain.txt"]);
        br.check_all();
        assert!(br.copy_selection(ClipboardMode::Copy));
        assert_eq!(br.status, "3 ITEMS COPIED - CTRL+V TO PASTE");
        // Navigate to dst: checks clear, clipboard survives.
        assert!(br.go_parent().is_some());
        assert_eq!(br.checked_count(), 0);
        assert!(br.can_paste());
        br.select(0); // dst (dirs first: dst, src)
        assert_eq!(br.selected_entry().unwrap().name, "dst");
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(br.cwd, std::fs::canonicalize(&dst).unwrap());

        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["tree", "link", "plain.txt"]);
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(br.status, "PASTED 3 ITEMS: tree, link, plain.txt");
        // Recursive contents landed; the symlink is a link,
        // not a copy of its target.
        assert_eq!(
            std::fs::read(dst.join("tree/nested/deep.txt")).unwrap(),
            b"deep"
        );
        assert_eq!(std::fs::read(dst.join("tree/top.txt")).unwrap(), b"top");
        assert_eq!(std::fs::read(dst.join("plain.txt")).unwrap(), b"plain");
        let link_meta = std::fs::symlink_metadata(dst.join("link")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            src.join("plain.txt")
        );
        // Source untouched; first pasted item selected;
        // clipboard kept for another paste.
        assert!(src.join("plain.txt").exists());
        assert_eq!(br.selected_entry().unwrap().name, "tree");
        assert!(br.can_paste());
        assert_eq!(br.clipboard().unwrap().label(), "3 COPIED");
    }

    #[test]
    fn copy_paste_same_dir_suffixes_and_never_overwrites() {
        let t = TempDir::new("cp2");
        t.file("a.txt", b"original");
        let mut br = Browser::new(&t.0);
        // Nothing checked: the cursor row is copied.
        assert!(br.copy_selection(ClipboardMode::Copy));
        assert_eq!(br.status, "1 ITEM COPIED - CTRL+V TO PASTE");
        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["a.txt copy"]);
        assert_eq!(br.status, "PASTED 1 ITEM: a.txt copy");
        assert_eq!(std::fs::read(t.0.join("a.txt")).unwrap(), b"original");
        assert_eq!(std::fs::read(t.0.join("a.txt copy")).unwrap(), b"original");
        // Pasting again suffixes further; selection follows.
        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["a.txt copy 2"]);
        assert_eq!(br.selected_entry().unwrap().name, "a.txt copy 2");
        assert_eq!(names(&br.entries), ["a.txt", "a.txt copy", "a.txt copy 2"]);
    }

    #[test]
    fn cut_paste_moves_and_clears_clipboard() {
        let t = TempDir::new("cut1");
        let src = t.dir("src");
        let dst = t.dir("dst");
        std::fs::write(src.join("move.txt"), b"move").unwrap();
        let mut br = Browser::new(&src);
        assert!(br.copy_selection(ClipboardMode::Cut));
        assert_eq!(br.status, "1 ITEM CUT - CTRL+V TO PASTE");
        assert!(br.go_parent().is_some());
        br.select(0); // dst
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["move.txt"]);
        assert!(!src.join("move.txt").exists());
        assert_eq!(std::fs::read(dst.join("move.txt")).unwrap(), b"move");
        // Clipboard cleared: a second paste says so honestly.
        assert!(!br.can_paste());
        assert!(br.paste().is_none());
        assert_eq!(br.status, "CLIPBOARD IS EMPTY");
    }

    #[test]
    fn cut_paste_same_dir_refused_clipboard_kept() {
        let t = TempDir::new("cut2");
        let sub = t.dir("sub");
        t.file("a.txt", b"a");
        let mut br = Browser::new(&t.0);
        br.move_down(); // a.txt
        assert!(br.copy_selection(ClipboardMode::Cut));
        // Paste without navigating: refused whole, nothing
        // moved or suffixed, clipboard kept.
        assert!(br.paste().is_none());
        assert_eq!(br.status, "CANNOT PASTE INTO THE FOLDER IT WAS CUT FROM");
        assert!(t.0.join("a.txt").exists());
        assert!(!t.0.join("a.txt copy").exists());
        assert!(br.can_paste());
        // Navigate into sub and paste there: works.
        br.select_first();
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["a.txt"]);
        assert!(sub.join("a.txt").exists());
        assert!(!t.0.join("a.txt").exists());
    }

    #[test]
    fn paste_dir_into_own_subdir_refused() {
        let t = TempDir::new("cp3");
        let outer = t.dir("outer");
        std::fs::create_dir_all(outer.join("inner/deeper")).unwrap();
        std::fs::write(outer.join("inner/file.txt"), b"x").unwrap();
        let mut br = Browser::new(&t.0);
        // Copy outer, then navigate into outer/inner/deeper.
        assert!(br.copy_selection(ClipboardMode::Copy));
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_))); // outer
                                                                          // Pasting into outer itself is also refused.
        let report = br.paste().unwrap();
        assert!(report.pasted.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "outer");
        assert!(report.failed[0].1.contains("INTO ITSELF"), "{report:?}");
        assert!(!outer.join("outer").exists());
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_))); // inner
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_))); // deeper
        let report = br.paste().unwrap();
        assert!(report.pasted.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert!(!outer.join("inner/deeper/outer").exists());
        // Cut variant: refused the same way, source intact,
        // item stays in the clipboard.
        let mut br = Browser::new(&t.0);
        assert!(br.copy_selection(ClipboardMode::Cut));
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_))); // outer
        let report = br.paste().unwrap();
        assert!(report.pasted.is_empty());
        assert!(outer.join("inner/file.txt").exists());
        assert!(br.can_paste(), "failed cut item stays in clipboard");
    }

    #[test]
    fn paste_partial_failure_reports_and_keeps_failed_cut() {
        let t = TempDir::new("cp4");
        let src = t.dir("src");
        let dst = t.dir("dst");
        std::fs::write(src.join("gone.txt"), b"g").unwrap();
        std::fs::write(src.join("here.txt"), b"h").unwrap();
        let mut br = Browser::new(&src);
        br.check_all();
        assert!(br.copy_selection(ClipboardMode::Cut));
        // gone.txt vanishes before the paste.
        std::fs::remove_file(src.join("gone.txt")).unwrap();
        assert!(br.go_parent().is_some());
        br.select(0); // dst
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["here.txt"]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "gone.txt");
        assert!(report.summary().starts_with("PASTED 1, FAILED 1: gone.txt"));
        assert!(dst.join("here.txt").exists());
        assert!(!src.join("here.txt").exists());
        // The failed item stays in the clipboard; the moved
        // one left it.
        let clipboard = br.clipboard().unwrap();
        assert_eq!(clipboard.items.len(), 1);
        assert_eq!(clipboard.items[0].name, "gone.txt");
    }

    #[test]
    fn cut_paste_across_filesystems_falls_back() {
        // /dev/shm is a different filesystem than the temp
        // dir on most Linux hosts; when it is not, this test
        // has nothing to prove and passes quietly. The
        // assertion is the outcome either way: moved, intact.
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let Ok(shm_meta) = std::fs::metadata(shm) else {
            return;
        };
        let t = TempDir::new("xdev");
        if std::fs::metadata(&t.0).unwrap().dev() == shm_meta.dev() {
            return;
        }
        let src = t.dir("src");
        std::fs::create_dir_all(src.join("tree")).unwrap();
        std::fs::write(src.join("tree/file.txt"), b"xdev").unwrap();
        let dst = shm.join(format!("rust-files-xdev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dst);
        std::fs::create_dir_all(&dst).unwrap();

        let mut br = Browser::new(&src);
        assert!(br.copy_selection(ClipboardMode::Cut)); // tree
                                                        // Jump straight to the other filesystem: fresh
                                                        // browser state is not needed — load via history is
                                                        // not available, so construct the paste by hand
                                                        // through a new Browser sharing the clipboard is not
                                                        // possible; instead navigate by opening a symlink.
        std::os::unix::fs::symlink(&dst, src.join("todst")).unwrap();
        // Re-list so the symlink shows, select it, open it.
        br.toggle_hidden();
        br.toggle_hidden();
        let i = br.entries.iter().position(|e| e.name == "todst").unwrap();
        br.select(i);
        assert!(matches!(br.open_selected(), OpenOutcome::Navigated(_)));
        assert_eq!(br.cwd, std::fs::canonicalize(&dst).unwrap());
        let report = br.paste().unwrap();
        assert_eq!(report.pasted, ["tree"], "{report:?}");
        assert_eq!(std::fs::read(dst.join("tree/file.txt")).unwrap(), b"xdev");
        assert!(!src.join("tree").exists(), "source removed after move");
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn rename_flow_replace_edit_and_refusals() {
        let t = TempDir::new("ren1");
        t.file("old.txt", b"o");
        t.file("taken.txt", b"t");
        let mut br = Browser::new(&t.0);
        assert_eq!(br.selected_entry().unwrap().name, "old.txt");
        // F2 path: prompt prefilled and selected; typing
        // replaces the whole name.
        assert!(br.begin_rename());
        let edit = br.edit_state().unwrap();
        assert_eq!(edit.text, "old.txt");
        assert!(edit.fresh);
        for c in "new.txt".chars() {
            br.edit_insert(c);
        }
        assert_eq!(br.edit_state().unwrap().text, "new.txt");
        assert!(br.confirm_edit());
        assert!(br.edit_state().is_none());
        assert_eq!(br.status, "RENAMED old.txt TO new.txt");
        assert!(t.0.join("new.txt").exists() && !t.0.join("old.txt").exists());
        assert_eq!(br.selected_entry().unwrap().name, "new.txt");

        // Rename onto an existing name: refused, prompt stays
        // open, nothing renamed; fix the name and confirm.
        assert!(br.begin_rename());
        for c in "taken.txt".chars() {
            br.edit_insert(c);
        }
        assert!(!br.confirm_edit());
        assert!(br.status.contains("NAME ALREADY EXISTS"), "{}", br.status);
        assert!(br.edit_state().is_some(), "prompt stays open to fix");
        assert!(t.0.join("new.txt").exists());
        br.edit_backspace(); // taken.tx
        br.edit_insert('2'); // taken.tx2
        assert!(br.confirm_edit());
        assert!(t.0.join("taken.tx2").exists());

        // Invalid name (slash): refused, prompt stays open.
        assert!(br.begin_rename());
        for c in "a/b".chars() {
            br.edit_insert(c);
        }
        assert!(!br.confirm_edit());
        assert!(br.status.contains("CANNOT CONTAIN"), "{}", br.status);
        // Esc path: cancel keeps the name.
        br.cancel_edit();
        assert_eq!(br.status, "RENAME CANCELLED");
        assert!(t.0.join("taken.tx2").exists());

        // Confirming the unchanged name is an honest no-op.
        assert!(br.begin_rename());
        assert!(br.confirm_edit());
        assert_eq!(br.status, "NAME UNCHANGED");
    }

    #[test]
    fn rename_single_checked_and_multi_check_refusal() {
        let t = TempDir::new("ren2");
        t.file("a.txt", b"a");
        t.file("b.txt", b"b");
        t.file("c.txt", b"c");
        let mut br = Browser::new(&t.0);
        // Check b.txt while the cursor sits on a.txt: rename
        // targets the checked item, and the check follows
        // the new name.
        br.move_down();
        br.toggle_checked();
        br.move_up();
        assert!(br.can_rename());
        assert!(br.begin_rename());
        assert_eq!(br.edit_state().unwrap().text, "b.txt");
        for c in "bee.txt".chars() {
            br.edit_insert(c);
        }
        assert!(br.confirm_edit());
        assert!(t.0.join("bee.txt").exists());
        assert!(br.is_checked("bee.txt"));
        // Two checked: rename refuses, button disabled.
        br.check_all();
        assert!(!br.can_rename());
        assert!(!br.begin_rename());
        assert_eq!(br.status, "RENAME WORKS ON ONE ITEM");
        assert!(br.edit_state().is_none());
        // Empty listing: nothing to rename or copy.
        let empty = TempDir::new("ren3");
        let mut br = Browser::new(&empty.0);
        assert!(!br.can_rename() && !br.can_copy() && !br.can_paste());
        assert!(!br.begin_rename());
        assert_eq!(br.status, "NOTHING TO RENAME");
        assert!(!br.copy_selection(ClipboardMode::Copy));
        assert_eq!(br.status, "NOTHING TO COPY");
    }

    #[test]
    fn new_folder_flow_and_refusals() {
        let t = TempDir::new("mkdir1");
        t.dir("existing");
        let mut br = Browser::new(&t.0);
        // Prefilled and selected; Enter as-is creates it.
        br.begin_new_folder();
        assert_eq!(br.edit_state().unwrap().text, "new folder");
        assert!(br.confirm_edit());
        assert_eq!(br.status, "CREATED FOLDER new folder");
        assert!(t.0.join("new folder").is_dir());
        assert_eq!(br.selected_entry().unwrap().name, "new folder");
        // Typing replaces the prefill.
        br.begin_new_folder();
        for c in "docs".chars() {
            br.edit_insert(c);
        }
        assert!(br.confirm_edit());
        assert!(t.0.join("docs").is_dir());
        assert_eq!(br.selected_entry().unwrap().name, "docs");
        // Existing name and empty name refuse, prompt stays.
        br.begin_new_folder();
        for c in "existing".chars() {
            br.edit_insert(c);
        }
        assert!(!br.confirm_edit());
        assert!(br.status.contains("NAME ALREADY EXISTS"));
        br.edit_backspace(); // existin (fresh was consumed)
        assert_eq!(br.edit_state().unwrap().text, "existin");
        br.cancel_edit();
        assert_eq!(br.status, "NEW FOLDER CANCELLED");
        br.begin_new_folder();
        br.edit_backspace(); // clears the selected prefill
        assert_eq!(br.edit_state().unwrap().text, "");
        assert!(!br.confirm_edit());
        assert_eq!(br.status, "NAME IS EMPTY");
        br.cancel_edit();
    }

    #[test]
    fn edit_typing_cursor_operations() {
        let t = TempDir::new("edit1");
        t.file("abcdef.txt", b"x");
        let mut br = Browser::new(&t.0);
        assert!(br.begin_rename());
        // Arrow key drops the selection; typing edits in place.
        br.edit_move_cursor(-4); // before ".txt"
        assert!(!br.edit_state().unwrap().fresh);
        br.edit_insert('X');
        assert_eq!(br.edit_state().unwrap().text, "abcdefX.txt");
        // Backspace and Delete around the cursor.
        br.edit_backspace();
        assert_eq!(br.edit_state().unwrap().text, "abcdef.txt");
        br.edit_delete_char(); // removes '.'
        assert_eq!(br.edit_state().unwrap().text, "abcdeftxt");
        // Home / End.
        br.edit_cursor_home();
        br.edit_insert('>');
        assert_eq!(br.edit_state().unwrap().text, ">abcdeftxt");
        br.edit_cursor_end();
        br.edit_insert('<');
        assert_eq!(br.edit_state().unwrap().text, ">abcdeftxt<");
        // Cursor clamps at both ends.
        br.edit_move_cursor(99);
        assert_eq!(br.edit_state().unwrap().cursor, ">abcdeftxt<".len());
        br.edit_move_cursor(-99);
        assert_eq!(br.edit_state().unwrap().cursor, 0);
        br.cancel_edit();
        assert!(t.0.join("abcdef.txt").exists());
    }
}
