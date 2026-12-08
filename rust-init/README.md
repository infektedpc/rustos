# rust-init — RustOS Linux PID 1 prototype

A minimal, capability-passing service supervisor for a Linux kernel:
the first concrete piece of the RustOS Linux-compat direction (Joel,
2026-12-08: RustOS is the Linux-compatible one of the two Rust OSes).
Built from Part 3(a) of the design spec in
`~/workspace/goals/rustos-operating-system-build/LINUX_COMPAT_DESIGN.md`.

Unlike the bare-metal RustOS kernel, this crate targets a Linux
kernel, so it builds and tests on an ordinary Linux host.

## What it does

- **Stage 0 mounts** — mounts `/proc`, `/sys`, `/dev`, `/tmp` (a
  failed mount is a warning, never fatal).
- **signalfd + epoll** — SIGCHLD/SIGTERM/SIGINT are blocked and
  routed through a signalfd into a single-threaded `polling` loop
  (zero CPU while idle).
- **Supervision** — spawns services from a TOML manifest, reaps
  children with `waitpid`, restarts per policy (`Always`,
  `OnFailure`, `Never`), and reaps orphaned grandchildren silently.
- **Crash-loop protection** — a service that dies within 1 second
  of starting waits 1 second before its next restart.
- **Clean shutdown** — on SIGTERM/SIGINT, terminates every service
  and powers off (only when actually PID 1; see below).
- **initctl control socket** — a Unix-domain socket
  (`/run/rust-init.sock` by default) serving binary `start` /
  `stop` / `restart` / `status` commands on the same
  single-threaded event loop — no new threads. The `initctl`
  client speaks the same versioned postcard protocol.

## Layout

- `src/lib.rs` — crate root.
- `src/manifest.rs` — TOML service manifests (`[[service]]` tables:
  `name`, `exec`, `args`, `after`, `restart`, `capabilities`).
- `src/mounts.rs` — Stage 0 mount table + `mount_virtual_filesystems`.
- `src/protocol.rs` — versioned postcard control messages + the
  length-prefixed framing (protocol version 1).
- `src/control.rs` — initctl Unix-socket server (non-blocking,
  incremental frames, one command per connection) + the shared
  framed-reply reader the client uses.
- `src/signals.rs` — signalfd setup, draining, and signal → action mapping.
- `src/supervisor.rs` — `Supervisor`: spawn, reap, restart policies,
  crash-loop delay, shutdown, plus the initctl control API
  (`start_service` / `stop_service` / `restart_service` /
  `handle_command`).
- `src/main.rs` — the PID 1 binary: mounts, signalfd, poller loop,
  manifest loading, control socket, shutdown → reboot.
- `src/bin/initctl.rs` — the `initctl` client binary.
- `tests/` — host supervision proof (see below).
- `examples/services.toml` — example manifest (seat-manager + compositor).

## Manifest

```toml
[[service]]
name = "compositor"
exec = "/bin/my-compositor"
after = ["seat-manager"]
restart = "OnFailure"
capabilities = ["DeviceAccess(/dev/dri/card0)"]
```

`after` is recorded for dependency ordering (a later piece);
services currently spawn in manifest order. `capabilities` is
recorded, not enforced yet: capability-based supervision (PID 1
opening handles and passing only those down) is a later piece.

## Build

```bash
cargo test            # full suite, host
cargo clippy -- -D warnings
cargo fmt --check
```

Static RISC-V build (the spec's target — drop the binary into an
initramfs as `/init`):

```bash
rustup target add riscv64gc-unknown-linux-musl
export CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER=riscv64-linux-musl-gcc
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target riscv64gc-unknown-linux-musl
```

The `RUSTFLAGS` line is load-bearing, not optional: without it
the musl build came out **dynamically linked** on Joel's box
(`file` showed `dynamically linked, interpreter
/lib/ld-musl-riscv64.so.1`), and the kernel could not exec it as
`/init` (`Failed to execute /init (error -2)`) because the
interpreter does not exist in a bare initramfs. With
`+crt-static` the binary is `static-pie linked` — verify with
`file target/riscv64gc-unknown-linux-musl/release/rust-init`
before packing the initramfs. The same flag applies to the
x86_64 musl build, which is how the static link is checked here
(no RISC-V cross linker on this VM).

## initctl

The control socket is `/run/rust-init.sock` by default
(`--socket <path>` overrides it, for tests and for dev hosts
where `/run` is not writable). The server binds it at startup; a
bind failure is a warning, never fatal — PID 1 keeps supervising
without it.

```bash
initctl status
initctl start <name>
initctl stop <name>
initctl restart <name>
initctl [--socket <path>] status
```

`status` prints one line per service:

```text
sleeper running pid=1234 restarts=0 last_exit=-
sleeper stopped pid=- restarts=0 last_exit=signal: 9 (SIGKILL)
```

`stop` terminates the service and marks it stopped, so the
restart policy does not respawn it; `start` brings it back under
a new pid. Exit code 0 on success, non-zero with the server's
error message on failure (unknown service, already running, not
running). The protocol is versioned postcard (version 1) over a
length-prefixed frame; a bad frame, a wrong version, or an
unknown service earns an `Err` reply, never a crash — and the
server stays up afterwards.

## Running (smoke test on a dev host)

```bash
cargo run -- --manifest examples/services.toml --no-mount
```

`--no-mount` skips the Stage 0 mounts (on a dev host they would
stack mounts on the live `/proc`, `/sys`, `/dev`, `/tmp`).
Send SIGTERM to stop it; it terminates its services and exits.
It never reboots unless it really is PID 1 — see the deviations.

## Tests

`cargo test` proves supervision on the host with real processes:

- `Always` restarts after a kill (new pid); `OnFailure` restarts
  only on non-zero exit; `Never` stays dead.
- Crash-loop guard: a service that exits immediately is delayed,
  not respawned in a tight loop.
- Orphaned grandchildren are reaped silently (proven via
  `waitpid` returning `ECHILD` afterwards).
- `shutdown()` terminates every service and leaves no zombies.
- signalfd really delivers SIGCHLD; the signal → action mapping.
- initctl, end to end: the real `rust-init` binary over the real
  socket, driven by the real `initctl` binary — `status` sees a
  running service, `stop` stops it (and the Always policy does
  not restart it), `start` brings it back under a new pid,
  `restart` changes the pid again, an unknown service fails with
  the server's error, and malformed bytes / an absurd frame
  length / a wrong protocol version each earn an `Err` reply while
  the server keeps serving afterwards.

The real mount function is deliberately *not* tested: it mutates
the mount namespace of the test process (as root it would stack
mounts on `/proc`, `/sys`, `/dev`, `/tmp`). The mount table is
tested instead; the real mounts run only as PID 1.

## Deviations from the spec prototype

Six, all deliberate and documented in the code:

1. **`rustix::signal::signalfd` does not exist.** rustix does not
   implement signalfd at all (`not_implemented!` in both rustix
   0.38 and 1.x — verified against the vendored sources). The
   signalfd half uses `nix` instead, the other crate in the spec's
   table ("rustix, nix"). Everything else stays on rustix 0.38.
2. **The spec's rustix feature list has one feature that does not
   exist.** `rustix` 0.38 has no `signal` feature (the signal module
   is not feature-gated); the crate uses `fs`, `mount`, `process`,
   `system`. The resolver proves this: it fails the build until
   `signal` is dropped.
3. **rustix's `waitpid`/`WaitStatus` API differs from the spec.**
   `WaitStatus` is a status word with `exited()` / `signaled()` /
   `exit_status()` accessors, not an `Exited`/`Signaled` enum; and
   rustix 0.38's `waitpid` drops the reaped pid from its return
   value and does not support the any-child case — its own docs say
   to use `wait` for that. The supervisor uses
   `rustix::process::wait(NOHANG)`, which returns `(Pid,
   WaitStatus)`. Same semantics, different call.
4. **Crash-loop delay is deadline-based, not a blocking sleep.**
   The prototype sleeps 1 second inside the reap loop, which also
   blocks SIGTERM handling. Here a crash schedules a `restart_at`
   deadline and the poller waits with a timeout until then. Same
   1-second delay, same trigger — the loop stays responsive.
5. **`reboot(PowerOff)` only fires when pid == 1.** The spec powers
   off unconditionally. Gating it means a smoke test on a dev host
   can never reboot the machine by accident.
6. **Children get a clean signal mask (a real bug fix).** The spec
   prototype spawns services with no mask reset, so they inherit
   PID 1's blocked SIGCHLD/SIGTERM/SIGINT — and then SIGTERM can
   never kill them (the signal just stays pending) and no SIGCHLD
   is ever delivered. `Supervisor::spawn` resets the mask to empty
   in a `pre_exec` hook between fork and exec. Found by the
   end-to-end test: the killed service never restarted until this
   was fixed.

## What is NOT here yet (spec's "next" list)

- Dependency ordering & readiness (wait until seatd creates its
  Unix socket before spawning the compositor).
- Capability enforcement (FD passing at spawn) and the seat daemon
  (spec Part 3b).
- FDT parsing for hardware discovery.
