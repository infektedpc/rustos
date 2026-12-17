# rust-terminal — the RustOS terminal

The first real desktop app after the launcher: a Wayland
`xdg_toplevel` window that runs a shell in a pty. Pty output
renders as text, keyboard input goes to the pty, and window
resizes update the pty's winsize. The terminal quits when the
shell exits — its lifetime is the shell's lifetime.

## Run it

```text
rust-terminal [--socket <wayland-socket>] [--width <px>] [--height <px>]
              [program [args...]]
```

Defaults: the Wayland socket is `$XDG_RUNTIME_DIR/wayland-0`
(or `/run/wayland-0` when unset — the same default the
compositor serves on), the window is 640x400 (53x28 cells),
the program is `/bin/sh`. Everything after the flags is the
command: `rust-terminal /bin/sh -c 'echo hi; sleep 30'`.

The pty is created with `nix::pty::forkpty`, so the child is
already a session leader with the slave as its controlling
terminal when it execs — job control works, and Ctrl-C
reaches the foreground process group as SIGINT through the
line discipline (the terminal never synthesizes the signal
itself). A program that cannot be exec'd exits 127 and the
terminal quits on the resulting EOF.

In the QEMU guest the terminal needs a shell in the
initramfs (`/bin/sh` — BusyBox). That is now provided by
the `rust-initramfs` crate at the repo root: it packs a
static BusyBox as `/bin/sh` (plus `rust-init` as `/init`
and the rest of the session stack) into a `newc` cpio
initramfs, and refuses to pack a dynamically linked
`/bin/sh` — a bare initramfs has no loader. See
`rust-initramfs/README.md` for the layout and how to get
the BusyBox binary. Until a guest is actually booted with
that initramfs on QEMU, the terminal can still only be
proven end-to-end on a dev host.

## The window

Pluto colors on a dark grey base (`#2E2E2E`): white text on
`#2E2E2E`, SGR colors from the basic 8 (see below). Text is
the launcher's built-in 5x7 bitmap font, reused from the
`rust-shell` crate as a path dependency — one source of
truth, not a second copy. Lowercase letters are real
x-height glyphs, so `hello` renders as `hello`; a real font
stack is a later piece for non-ASCII text.

One cell is a glyph at scale 2: 12 px wide by 14 px tall, so
a 640x400 window is 53 columns by 28 rows. The cursor is a
solid block — the cursor cell drawn with foreground and
background swapped — and it does **not** blink: blinking
would need a timer in the event loop and would make the
pixels time-dependent. A solid cursor is the documented
first-slice choice. In scrollback mode the cursor is hidden:
the live cursor is not in the view.

## Scrollback

The terminal keeps a scrollback ring of 1000 lines, and the
view can move through it:

- **Shift+PageUp** scrolls the view one screenful toward
  older output; **Shift+PageDown** one screenful toward the
  live bottom. Each press moves one screenful, clamped to
  the oldest lines / the live bottom.
- The **mouse wheel** scrolls the view 3 lines per step
  (wheel up from the live bottom enters scrollback mode).
- While the view is up, the pty keeps running and new output
  keeps appending to the ring and the screen — the view stays
  on the same lines until the user returns to the bottom.
- **Any key that types exits scrollback mode**: a printable
  key, Enter, Tab, Backspace, an arrow key, or a Ctrl
  combination returns the view to the live bottom first, and
  the bytes still go to the pty as usual. Modifier-only keys
  and the scroll keys themselves do not exit the mode.
- A **scrollbar** is drawn on the right edge (a 4 px strip)
  whenever the ring holds any lines: the track is a darker
  grey, the thumb is Pluto accent blue `#3E88FF`, its height
  is proportional to visible rows / total lines (floored at
  8 px), and its position shows the view's offset — top for
  the oldest lines, bottom for live. With no scrollback there
  is no bar. The bar sits over the last column's spacing, so
  for the default 640 px window it covers no glyph at all.

Plain PageUp / PageDown (no Shift) send `ESC[5~` /
`ESC[6~` to the pty, so programs like `less` keep working —
except while a search is open, where they scroll the view
instead (see Search below).

## Search

`/` opens a search over the whole scrollback ring plus the
live screen, from the current view position downward toward
newer output:

- While searching, typed characters go to the query, not
  the pty; **Backspace** edits the query, **Enter** steps to
  the next match, **Esc** cancels the search and returns to
  the live bottom. A second `/` is just a query character —
  Esc is the one cancel key.
- Matches are case-insensitive substring matches (matching
  ignores case by design); matches within one line never
  overlap.
- The **current match** is highlighted in Pluto accent blue
  `#3E88FF`, **other matches** in ext purple `#CF7DFF` — the
  highlight comes from the live ring contents, recomputed on
  every pty drain, so it never goes stale while output
  appends. The view jumps to each match (centered when
  there is room) and stays on it while new output appends,
  the same as the scrollback viewer.
- The **prompt** is drawn on the last grid row:
  `/query  N of M`, `N of M (wrapped)` when Enter wrapped
  around the end of the ring, `no match` when nothing
  matches. A query longer than the row is truncated from the
  left (its tail is shown) so the status stays visible. The
  live cursor is hidden while searching; the prompt has its
  own block cursor after the query.
- **PageUp / PageDown** (plain or shifted) scroll the view
  one screenful and stay in the search; the **mouse wheel**
  scrolls the view without exiting the search either. Any
  other key that would send bytes to the pty (arrows, Tab,
  Ctrl combinations, ...) exits the search AND scrollback
  first — the viewer's exit rule — and the bytes still go to
  the pty as usual.
- One honest corner: a match on the very last line of the
  document lands on the prompt row, so the prompt covers it
  (the status line still says which match it is). Enter
  steps on to the next match, and Esc returns to the live
  bottom where the line is visible.

## Keys

| Key | Sends to the pty |
|-----|------------------|
| Letters / digits / punctuation | The character (Shift gives the shifted one) |
| Enter | `\r` |
| Tab | `\t` |
| Backspace | `0x7F` |
| Escape | `0x1B` |
| Up / Down / Right / Left | `ESC[A` / `ESC[B` / `ESC[C` / `ESC[D` |
| PageUp / PageDown | `ESC[5~` / `ESC[6~` (in search mode: scroll the view, stay in search) |
| Shift+PageUp / Shift+PageDown | Scroll the view through the scrollback (never sent to the pty) |
| `/` | Open scrollback search (nothing sent to the pty) |
| In search mode: typing / Backspace | Edit the query (nothing sent to the pty) |
| In search mode: Enter | Step to the next match (wraps at the end of the ring) |
| In search mode: Esc | Cancel the search, back to the live bottom |
| Ctrl + letter | The control code (`Ctrl-C` → `0x03`, `Ctrl-D` → `0x04`, ...) |
| Ctrl + `[` / `\` / `]` | `0x1B` / `0x1C` / `0x1D` |
| Ctrl + anything else | Nothing |

The keymap is a fixed US layout table (base + shifted),
not xkbcommon: the client never parses the keymap the
compositor sends. Modifier state (Shift / Ctrl / Alt) is
tracked from the modifier keys' own press/release events —
the compositor sends no `modifiers` event, so the client
cannot learn them any other way — and is seeded from the
`enter` event's held-keys list, so a Shift held before the
window gains focus is still honored. Alt combinations
produce nothing in this slice. F-keys and unknown keys
produce nothing.

The pointer is bound for wheel scrolling only (see
Scrollback): motion and button events are ignored, since
this slice has no mouse selection. The wheel uses
`axis_discrete` (pointer version 5, which this compositor
serves); the raw `axis` value is accumulated and applied on
`frame`, so a smooth-scroll source without discrete steps
still scrolls. A pre-v5 pointer that sends axis events
without frames would never scroll here — a documented limit,
not a silent one.

## Resize

A nonzero `xdg_toplevel` configure resizes the grid and the
pty: the terminal model is resized (content kept where it
fits), the pty gets `TIOCSWINSZ` + `SIGWINCH`, and the shm
pool + buffer are recreated at the new size. The initial
configure is 0x0 ("client picks its size") and is ignored.
One honest limit: this compositor never sends a nonzero
configure in this slice (no resize gestures), so the
configure→resize path is exercised in tests by driving the
same handler directly, and the integration test asserts the
initial winsize through `stty size` instead.

## ANSI subset

Anything outside this subset is consumed and ignored, never
printed and never a crash:

- Printable text, `\n` (down, same column), `\r` (column
  0), backspace, tab (next multiple of 8), bell (ignored)
- `ESC[<n>A/B/C/D` cursor movement, `ESC[<row>;<col>H`
  (and `F`) cursor position (1-based, defaults 1)
- `ESC[2J` clear screen (visible screen only — scrollback
  is kept; `ESC[3J` clears the scrollback), `ESC[0J` /
  `ESC[1J` erase to end / from start of screen, `ESC[K`
  erase in line (0/1/2)
- SGR `ESC[<n>m`: `0` reset, `30–37` foreground,
  `40–47` background, `39`/`49` default colors. Bold,
  reverse, 256-color, and everything else is ignored.

The 8 colors: black `#000000`, red `#CC0000`, green
`#00CC00`, yellow `#CCCC00`, blue `#0000CC`, magenta
`#CC00CC`, cyan `#00CCCC`, white `#FFFFFF`.

A multi-byte UTF-8 character split across two reads is held
for the next read, not replaced; an invalid byte is skipped.
Non-ASCII characters occupy a cell but render blank (the
font has no such glyphs).

## How it draws

One shm buffer (`WlShm`, `Argb8888`) on a memfd, rewritten
in place on every redraw and re-committed; the compositor
releases the buffer after reading it, so a single buffer is
safe. The terminal redraws when pty output arrives or a key
marks the frame dirty. A resize drops the pool + buffer and
recreates them at the new size.

## What is NOT in this slice

Tabs, split panes, font selection, clipboard, mouse
selection, Alt combinations, xkbcommon layouts, or a
blinking cursor.
