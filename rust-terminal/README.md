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
initramfs (`/bin/sh` — BusyBox): the current initramfs has
no shell yet, so the terminal can only run on a dev host
until that lands.

## The window

Pluto colors on a dark grey base (`#2E2E2E`): white text on
`#2E2E2E`, SGR colors from the basic 8 (see below). Text is
the launcher's built-in 5x7 bitmap font, reused from the
`rust-shell` crate as a path dependency — one source of
truth, not a second copy. It is uppercase-only on purpose
(lowercase folds to uppercase, so `hello` renders as
`HELLO`); a real font stack is a later piece.

One cell is a glyph at scale 2: 12 px wide by 14 px tall, so
a 640x400 window is 53 columns by 28 rows. The cursor is a
solid block — the cursor cell drawn with foreground and
background swapped — and it does **not** blink: blinking
would need a timer in the event loop and would make the
pixels time-dependent. A solid cursor is the documented
first-slice choice.

The terminal keeps a scrollback ring of 1000 lines, but this
slice never shows it (no scrollback viewer, no search) — it
is kept for later pieces. Wrapping is *deferred* (the
real-terminal behavior): text that exactly fills the last
column does not scroll until the next printable character
arrives — the cursor sits at the last column with the wrap
pending, and any cursor movement or erase cancels it.

## Keys

| Key | Sends to the pty |
|-----|------------------|
| Letters / digits / punctuation | The character (Shift gives the shifted one) |
| Enter | `\r` |
| Tab | `\t` |
| Backspace | `0x7F` |
| Escape | `0x1B` |
| Up / Down / Right / Left | `ESC[A` / `ESC[B` / `ESC[C` / `ESC[D` |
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

The pointer is deliberately not bound: this slice has no
mouse selection, so it never asks for `wl_pointer`.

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

Tabs, split panes, font selection, scrollback viewing or
search, clipboard, mouse selection, Alt combinations,
xkbcommon layouts, or a blinking cursor.
