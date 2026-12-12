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

The header shows the current path (truncated from the left
when it is too long, so the deepest directory stays visible).
Each row is a type marker — `[D]` directory (blue), `[F]`
file, `[L]` symlink (purple), `[-]` other — the name, and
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
| `.` | Toggle hidden files |
| Esc | Quit |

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

**Errors never crash.** A directory that cannot be read
(permission denied, or vanished since the listing) leaves
the browser where it was, with the reason in the status
line. Going to the parent at `/` stays and says
`ALREADY AT /`. An entry whose metadata cannot be read is
still listed (marker `[-]`).

## Pointer

- **Hover** over a row selects it (without opening).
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

Opening files (waits for an editor app), create / rename /
delete / copy / move, multi-select, sorting options, icons,
thumbnails, a path text-entry, search, or tabs.
