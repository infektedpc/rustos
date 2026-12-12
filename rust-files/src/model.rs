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
/// the scroll offset (first visible entry), and the status
/// line. `viewport` is how many rows the window shows; the
/// client updates it on resize, and every selection move keeps
/// the selection inside the visible window.
pub struct Browser {
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub selected: usize,
    pub scroll: usize,
    pub show_hidden: bool,
    pub status: String,
    viewport: usize,
}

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
            match self.load(&entry.path) {
                Ok(()) => {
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
        match self.load(&parent) {
            Ok(()) => {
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
}
