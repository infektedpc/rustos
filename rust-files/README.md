# rust-files — the RustOS file manager

The third desktop app after the launcher and the terminal: a
Wayland `xdg_toplevel` window listing one directory, with
keyboard and pointer navigation. Directories first, then
files, each sorted alphabetically.

## Run it

```text
rust-files [--socket <wayland-socket>] [--width <px>] [--height <px>]
           [start-dir]
```

Defaults: the Wayland socket is `$XDG_RUNTIME_DIR/wayland-0`
(or `/run/wayland-0` when unset — the same default the
compositor serves on), the window is 640x400, the start
directory is `$HOME` (or `/` when unset). A start directory
that does not exist, is not a directory, or cannot be read
falls back to `/` with a status note saying so — the app
always opens somewhere usable.

## The window

Pluto colors on a dark grey base (`#2E2E2E`): white text,
`#3E88FF` selection blue, `#A1C0EB` status text, `#CF7DFF`
purple accent. Text is the launcher's built-in 5x7 bitmap
font, reused from the `rust-shell` crate as a path dependency
— one source of truth, not a second copy. It is
uppercase-only on purpose (lowercase folds to uppercase, so
`notes.txt` renders as `NOTES.TXT`); a real font stack is a
later piece.

The header has Back / Forward / Up buttons on the left
(drawn triangle glyphs) and the current path after them
(truncated from the left when it is too long, so the deepest
directory stays visible). Under it, a toolbar holds the
file-operation buttons: Copy, Cut, Paste, Rename, New
Folder, Delete (labels abbreviate to `NEW` / `DEL`, then
shrink to smaller text, on narrow windows). Buttons have
honest disabled states — dimmed, and clicking one does
nothing: Back and Forward follow the history stacks, Up
disables at `/`, Copy/Cut need a checked item or a cursor
row, Paste needs a non-empty clipboard, Rename needs
exactly one target (one checked item, or the cursor row),
Delete needs a checked item. Enabled buttons highlight on
hover (Pluto blue; purple for Delete).
Each row is a checkbox (purple fill with a white check when
the entry is multi-selected — distinct from the blue cursor
row; a checked entry's name is also purple when it is not
the cursor row), a type marker — `[D]` directory (blue),
`[F]` file, `[L]` symlink (purple), `[-]` other — the name, and
the size right-aligned for files (`512 B`, `1.5 KB`, `2 MB`;
binary units). A symlink to a directory sorts with the
directories but keeps its `[L]` marker. Hidden entries (name
starts with `.`) are excluded until `.` toggles them on.

When the listing overflows the window, a scrollbar is drawn
on the right edge (a 4 px strip, the terminal viewer's
style): the track is a darker grey, the thumb is Pluto
accent blue `#3E88FF`, its height is proportional to visible
rows / total entries (floored at 8 px), and its position
shows the scroll offset. With no overflow there is no bar.

## Keys

| Key | Does |
|-----|------|
| Up / Down | Move the selection (clamps at the ends, repeats on hold) |
| PageUp / PageDown | Move the selection by one screenful (clamps) |
| Home / End | Jump to the first / last entry |
| Enter / Right | Open the selected entry (see below) |
| Backspace / Left | Go to the parent directory (repeats on hold) |
| Alt+Left / Alt+Right | Back / Forward in navigation history |
| Space | Check / uncheck the cursor row (multi-select) |
| Shift+Up / Shift+Down | Extend the checked selection |
| Ctrl+A | Check every visible entry |
| Ctrl+C / Ctrl+X | Copy / cut the checked entries (or cursor row) |
| Ctrl+V | Paste into the current directory |
| F2 | Rename the checked entry (or cursor row) |
| Ctrl+Shift+N | New folder |
| Delete | Delete the checked entries (confirmation first) |
| `.` | Toggle hidden files |
| Esc | Quit (or cancel the delete confirmation / name prompt) |

Up/Down **clamp** rather than wrap — a deliberate difference
from the launcher, whose short service list wraps: one extra
Down at the last file of a long listing should not jump back
to the first directory. Action keys (Enter, Esc, `.`, Home,
End) fire once per press, so holding Enter cannot tunnel
through directories; movement keys repeat on hold.

**Opening an entry:** a directory (or a symlink to one)
navigates into it, and the header shows the canonical path
it landed on. A file shows its info in the status line —
`NAME - 1.5 KB - MODIFIED 2026-12-12 01:19 UTC` — because
there is **no editor app yet**, and a fake "open" that does
nothing would be a lie. Opening files waits for an editor
app; when one exists, Enter on a file is where it will hook
in. A broken symlink says `BROKEN SYMLINK` instead of
pretending to have a size.

**History** is browser-style: navigating into a directory
or to the parent pushes the directory you left onto the
back stack and clears the forward stack; Back/Forward (the
header buttons, Alt+Left/Right, or the mouse side buttons)
walk the stacks, selecting the directory you came from when
you land in its parent. A history entry that has vanished
reports an error, stays put, and is discarded so the next
Back reaches the entry behind it.

**Multi-select and delete.** Space checks the cursor row,
Shift+Up/Down extends the checked set, Ctrl+A checks
everything visible; the footer shows the checked count.
The checked set belongs to the current directory and clears
on every navigation (toggling hidden files prunes checks
that are no longer visible), so a stale selection can never
delete files somewhere you have left. The Delete button
(or Delete key) opens a confirmation listing what will be
deleted — count, names (first six, then "AND N MORE"), and
the warning that deletion is **permanent; there is no
trash** in this slice. Enter/Y or the panel's Delete button
confirms; Esc/N or Cancel cancels and keeps the checks.
Nothing is deleted before that confirm. Files and symlinks
unlink (a symlink's target is never touched); empty
directories delete; **non-empty directories are refused**
in this slice — the confirmation names them up front
("NOT EMPTY - WILL NOT DELETE") and recursive delete does
not exist yet. Partial failures are reported item by item
in the status line (`DELETED 2, FAILED 1: NAME - REASON`),
never silently skipped, and failed items stay checked.

**Copy, cut, paste.** Ctrl+C / Ctrl+X (or the toolbar
buttons) take the checked entries, or the cursor row when
nothing is checked, into an **internal clipboard** — there
is no `wl_data_device` yet, so copy/paste does not
interoperate with other apps. The clipboard survives
navigation (that is the point; the checked set still clears
as above), the status line says what is held
(`3 ITEMS COPIED - CTRL+V TO PASTE`), and the footer keeps
a `3 COPIED` / `1 CUT` label up until the clipboard
empties. Ctrl+V pastes into the current directory: copy is
recursive (directories copy whole, symlinks are recreated
as links — the target is never followed), cut is a move
(rename, with a copy+delete fallback when source and
destination are on different filesystems). Paste **never
overwrites**: a name that already exists is auto-suffixed
(`name copy`, `name copy 2`, …, on the whole name, so
`file.txt` becomes `file.txt copy`) and the status line
reports the final names. Refused, with the reason named:
pasting a directory into itself or its own subdirectory
(per item), and cut-pasting into the directory the items
were cut from (whole paste; the clipboard is kept so you
can navigate elsewhere). Partial failures are reported
item by item (`PASTED 2, FAILED 1: NAME - REASON`); a
copy that fails part-way through a directory leaves the
partial copy in place, like `cp`. After a paste the
listing refreshes, checks clear, and the first pasted item
is selected. Copy keeps the clipboard for another paste;
cut clears the items that moved and keeps the failures.

**Rename and new folder.** F2 (or Rename) renames the
single checked entry, or the cursor row when nothing is
checked; several checked entries disable it — rename is a
single-item operation. Ctrl+Shift+N (or New Folder) makes
a folder, prefilled `new folder`. Both open the same
text-field prompt with the prefilled name **selected**:
typing replaces it whole, arrow keys / Home / End drop
the selection and edit in place, Backspace/Delete edit,
Enter (or the panel button) confirms, Esc cancels without
quitting. While the prompt is open all typing goes to the
field — `.`, Space, everything — and Ctrl/Alt combos are
ignored so they cannot corrupt the edit. Typing is a fixed
US layout with Shift for capitals and symbols (no Caps
Lock). An empty name, a name containing `/`, `.`/`..`, or
a name that already exists is refused with the reason in
the status line and the prompt stays open to fix it;
nothing is renamed or created. Renaming to the same name
is a no-op that says so. After a successful rename or
creation the listing refreshes with the result selected.
Two display limits, both from the 5x7 font: lowercase
folds to uppercase in the field and the listing (the real
filename keeps its case — renaming `notes.txt` by typing
`NOTES.TXT` really does change the case), and characters
outside the font (`[ ] { } ;` backtick `~ \ | ^ $`) type
and save fine but render blank.

**Errors never crash.** A directory that cannot be read
(permission denied, or vanished since the listing) leaves
the browser where it was, with the reason in the status
line. Going to the parent at `/` stays and says
`ALREADY AT /`. An entry whose metadata cannot be read is
still listed (marker `[-]`).

## Pointer

- **Header and toolbar buttons** — Back / Forward / Up and
  Copy / Cut / Paste / Rename / New Folder / Delete are
  clickable; disabled ones are dimmed and inert. The mouse
  **side buttons** go Back / Forward too. While a
  confirmation or name prompt is open, only its buttons
  respond.
- **Hover** over a row selects it (without opening); hover
  over a button highlights it.
- **Single click** (left button) selects the row.
- **Double-click** — two left presses on the same row within
  400 ms — opens it, the same as Enter.
- **Wheel** scrolls the list 3 rows per step without moving
  the selection (the next keyboard move scrolls the
  selection back into view). The wheel uses `axis_discrete`
  (pointer version 5, which this compositor serves); the raw
  `axis` value is accumulated and applied on `frame`, so a
  smooth-scroll source without discrete steps still scrolls.
  A pre-v5 pointer that sends axis events without frames
  would never scroll here — a documented limit, not a silent
  one.
- Leaving the window clears the hover (the selection stays
  where the pointer left it).

## Resize

A nonzero `xdg_toplevel` configure resizes the window: the
visible-row count is recomputed, the scroll window re-clamps
around the selection, and the shm pool + buffer are
recreated at the new size. The initial configure is 0x0
("client picks its size") and is ignored. One honest limit,
the same as the terminal's: this compositor never sends a
nonzero configure in this slice (no resize gestures), so the
configure→resize path is exercised by the model's viewport
tests rather than live.

## How it draws

One shm buffer (`WlShm`, `Argb8888`) on a memfd, rewritten
in place on every redraw and re-committed; the compositor
releases the buffer after reading it, so a single buffer is
safe. The file manager redraws when a key, click, or wheel
step marks the frame dirty. A resize drops the pool + buffer
and recreates them at the new size.

## What is NOT in this slice

Opening files (waits for an editor app), clipboard
interoperability with other apps (`wl_data_device`),
drag and drop, recursive delete (non-empty directories are
refused for now), a trash/recycle bin, sorting options,
icons, thumbnails, a path text-entry, search, or tabs.
