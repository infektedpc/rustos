# rust-shell — the RustOS launcher

The first real desktop client: a minimal Wayland launcher window
on the compositor's socket. It lists the services the supervisor
runs, lets you pick one by keyboard, and launches it by telling
PID 1 to start it — the same `initctl` protocol, over the same
socket.

## Run it

```text
rust-shell [--socket <wayland-socket>] [--supervisor <initctl-socket>]
           [--manifest <services.toml>] [--width <px>] [--height <px>]
```

Defaults: the Wayland socket is `$XDG_RUNTIME_DIR/wayland-0`
(or `/run/wayland-0` when unset — the same default the
compositor serves on), the supervisor socket is
`/run/rust-init.sock`, the window is 640x400.

The app list comes from the supervisor's `Status` when it
answers (names *and* live states — the real source of truth).
When the supervisor cannot be reached, `--manifest` is the
fallback (names only, states unknown); with neither, the window
still opens and says `NO SERVICES` plus the reason in the
status line.

## The window

Pluto colors on a dark grey base (`#2E2E2E`): a `RUSTOS` title
and a UTC clock on top, one row per service (name left, state
right — `RUNNING` / `STOPPED` / `WAITING` / `UNKNOWN`), the
selected row filled `#3E88FF`, and a footer with the keys and
the status line (last launch result or error).

Text is a built-in 5x7 bitmap font — no font files to ship in
the initramfs, and every glyph is pixel-testable. Lowercase
letters are real x-height glyphs (ascenders reach the top
row, descenders the bottom), so `seat-manager` renders as
`seat-manager`; a real font stack is a later piece if the
launcher ever needs non-ASCII text.

The clock is UTC, not local time: the initramfs has no
timezone database, and a clock that is honest about being UTC
beats one that guesses wrong.

## Keys and pointer

| Key | Action |
|-----|--------|
| Up / Down | Move the selection (wraps at the ends; holding the key repeats) |
| Enter | Launch the selected service (`Start` to the supervisor) |
| Esc | Quit |

| Pointer | Action |
|---------|--------|
| Hover over a row | Move the selection there (no launch) |
| Left-click a row | Select it and launch it, the same as Enter |
| Leave the window | Clear the hover (the selection stays where the pointer left it) |

Wheel events are ignored — the launcher has nothing
scrollable.

Enter reports the result in the status line: `STARTED <NAME>`
on success (the row flips to `RUNNING` after a fresh status
query), `FAILED: <reason>` when the supervisor refuses — e.g.
starting a service that is already running, or one whose
dependencies are not ready. The shell never forks services
itself and never pretends a launch worked.

## How it draws

One shm buffer (`WlShm`, `Argb8888`) on a memfd, rewritten in
place on every redraw and re-committed; the compositor releases
the buffer after reading it, so a single buffer is safe. The
shell redraws on key/pointer/launch changes and once a second for the
clock (the event loop waits on the Wayland socket with a 1 s
poller timeout).

## What is NOT in this slice

- **Touch, drag, or multi-pointer.** Pointer only: hover,
  left-click, wheel ignored.
- **dmabuf.** The compositor is shm-only; the shell draws shm.
- **A full app store, settings, or multi-monitor support.**
  Later pieces.
- **The shell launching itself.** The shell lists every service
  the supervisor reports, including itself when it is one; Enter
  on a running service reports the supervisor's error, as it
  should.

## In the boot manifest

`rust-init`'s `examples/services.toml` has a `shell` entry:
it runs after the compositor, with `restart = "OnFailure"`,
so the desktop comes up as seat-manager → compositor → shell.
