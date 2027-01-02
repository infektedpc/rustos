# rust-init — RustOS Linux PID 1 prototype

A minimal, capability-passing service supervisor for a Linux kernel:
the first concrete piece of the RustOS Linux-compat direction
(2026-12-08: RustOS is the Linux-compatible one of the two Rust OSes).
Built from Part 3(a) of the design spec in
`~/workspace/goals/rustos-operating-system-build/LINUX_COMPAT_DESIGN.md`.

Unlike the bare-metal RustOS kernel, this crate targets a Linux
kernel, so it builds and tests on an ordinary Linux host.

## What it does

- **Stage 0 mounts** — mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp` (a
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
- **Capability enforcement** — a service's `DeviceAccess`
  capabilities are real: PID 1 opens each listed device and passes
  the fd down at a fixed number (fds 3, 4, 5, ... in manifest
  order). A `SeatAccess` capability is fulfilled the same way,
  but the fd comes from the seat daemon: the supervisor asks it
  for the named device over the seat socket at spawn time and
  passes the received fd down. A missing device, a down seat
  daemon, or an unknown seat device fails that service's spawn
  with a clear error, never PID 1.
- **Dependency ordering & readiness** — services spawn in
  topological order of their `after` lists, and a service is only
  released once every service in its `after` list is *ready*:
  running, and — if it declares a `ready_socket` — with that
  socket path in existence. A service whose dependencies are not
  ready waits (see `initctl status`) instead of spawning; the
  supervisor re-checks every 250 ms while anything waits, and a
  periodic log line names what is blocked. Waiting never wedges
  the supervisor: initctl keeps working and other services keep
  running.
- **initctl control socket** — a Unix-domain socket
  (`/run/rust-init.sock` by default) serving binary `start` /
  `stop` / `restart` / `status` commands on the same
  single-threaded event loop — no new threads. The `initctl`
  client speaks the same versioned postcard protocol.
- **Seat daemon** — `rust-seat` opens the GPU (`/dev/dri/card0`)
  and the input nodes (`/dev/input/event*`) and serves their fds
  over its own Unix socket (`/run/seat.sock`) via SCM_RIGHTS, so
  the compositor can run unprivileged. It is a normal supervised
  service, managed by initctl like any other.

## Layout

- `src/lib.rs` — crate root.
- `src/manifest.rs` — TOML service manifests (`[[service]]` tables:
  `name`, `exec`, `args`, `after`, `ready_socket`, `restart`,
  `capabilities`) + a top-level `seat_socket` field + the
  dependency-graph validation and topological sort.
- `src/mounts.rs` — Stage 0 mount table + `mount_virtual_filesystems`.
- `src/protocol.rs` — versioned postcard control messages + the
  length-prefixed framing (protocol version 1).
- `src/control.rs` — initctl Unix-socket server (non-blocking,
  incremental frames, one command per connection) + the shared
  framed-reply reader the client uses.
- `src/seat.rs` — seat daemon library (spec Part 3b): device
  registry, DRM master / EVIOCREVOKE ioctls, the seat socket
  protocol (device requests + session commands), the
  `SeatDaemon` server, the session state machine (create /
  switch / end, grant records, the event log), the poll-based
  VT monitor (VT_GETSTATE), and the `request_gpu_fd` /
  `request_device_fd` / `seat_command` clients.
- `src/signals.rs` — signalfd setup, draining, and signal → action mapping.
- `src/supervisor.rs` — `Supervisor`: spawn, reap, restart policies,
  crash-loop delay, shutdown, capability fd passing at spawn,
  dependency ordering & readiness (`after` enforcement,
  `ready_socket`, waiting state, 250 ms readiness poll), plus
  the initctl control API (`start_service` / `stop_service` /
  `restart_service` / `handle_command`).
- `src/main.rs` — the PID 1 binary: mounts, signalfd, poller loop,
  manifest loading, control socket, shutdown → reboot.
- `src/bin/initctl.rs` — the `initctl` client binary.
- `src/bin/rust_seat.rs` — the `rust-seat` seat daemon binary.
- `src/bin/seat_request.rs` — the `seat-request` client binary.
- `src/bin/fd_probe.rs` — the `fd-probe` diagnostic helper (reads
  named fds into files; proves a service received its capability
  fds, and is used by the tests).
- `tests/` — host supervision proof (see below).
- `examples/services.toml` — example manifest (seat-manager + compositor).

## Manifest

```toml
seat_socket = "/run/seat.sock"

[[service]]
name = "seat-manager"
exec = "rust-seat"
args = ["--gpu", "/dev/dri/card0"]
restart = "Always"
ready_socket = "/run/seat.sock"

[[service]]
name = "compositor"
exec = "/bin/my-compositor"
after = ["seat-manager"]
restart = "OnFailure"
capabilities = ["SeatAccess(gpu)", "SeatAccess(input0)"]
```

`after` is **enforced** (spec Part 1 item 1 + Part 2 Stage 1 →
Stage 2 → Stage 3) — see the ordering section below.
`capabilities` are **enforced** (spec Part 1 item 3) — see below.
A malformed capability entry (`DeviceAccess()` empty, `SeatAccess()`
empty or naming a device with whitespace, unbalanced parens, a
relative path, or an empty string) fails the whole manifest load
with the bad entry named, so the supervisor never starts with a
capability it cannot honour. The same goes for the dependency graph:
an `after` naming an unknown service, a dependency cycle (named in
full, e.g. `dependency cycle: a -> b -> a`), a duplicate service
name, or a relative `ready_socket` or `seat_socket` path each reject
the whole load. A rejected manifest never kills PID 1 — the binary
logs the reason and falls back to its built-in services.

## Dependency ordering & readiness

The race this fixes: the compositor asking the seat daemon for a
GPU fd before the daemon has created its socket. Two rules:

1. **Order.** Services spawn in topological order of their
   `after` lists (resolved at manifest load), not in manifest
   order. Listing the compositor first in the file still spawns
   the seat manager first.
2. **Readiness, not just "started".** A service is *ready* when
   it is running and — if it declares `ready_socket` — that
   socket path exists. `ready_socket` is declared by the service
   that becomes ready (the seat daemon declares
   `ready_socket = "/run/seat.sock"`), and its dependents list
   it in `after`. A service with no `ready_socket` is ready as
   soon as it is running. A service that has exited is never
   ready, even if a stale socket file lingers.

A service whose dependencies are not ready **waits** instead of
spawning: `initctl status` shows `waiting` with `waiting_on`
naming the blockers, the log gets one line when it first starts
waiting (`compositor waiting for dependencies: seat-manager
(socket /run/seat.sock missing)`) and a summary every 5 seconds
while it waits. Waiting is indefinite — there is no timeout —
and it never wedges the supervisor: initctl keeps answering,
other services keep running, and the event loop wakes every
250 ms while anything waits to re-check (a socket file appearing
is not an event the poller sees, so the loop polls for it;
idle, with nothing waiting, the loop still sleeps until the
next signal).

Three operator rules, all deliberate:

- **Manual `start` fails fast.** `initctl start` of a service
  whose dependencies are not ready errors naming the blocker
  (`service 'compositor' cannot start: waiting for
  seat-manager (not running)`) instead of queueing silently.
  Automatic supervision waits; manual commands do not. Start
  the dependency first, then the dependent.
- **Manual `stop` does not cascade.** Stopping a service does
  not stop its dependents — they keep running with the fds and
  handles they already hold. What changes is readiness: if a
  dependent exits while its dependency is down, it waits instead
  of respawning, and it comes back on its own when the
  dependency is ready again.
- **Waiting supersedes the crash delay.** If a service crashes
  while a dependency is down, it waits for the dependency
  rather than serving out its 1-second crash-loop delay; the
  crash window re-arms on the respawn.

## Capabilities — what is enforced, and the boundary

Every capability entry of a service that takes an fd is passed
down to the child at a fixed fd number: the entries, in manifest
order, land on fds **3, 4, 5, ...** (fds 0/1/2 stay stdio), whether
they are `DeviceAccess` or `SeatAccess` — the two forms share one
numbering, in one order. `Other` entries are recorded only — they
take no fd and consume no number.

- `DeviceAccess(path)` — PID 1 opens the device node itself
  (read-write) and passes the fd down.
- `SeatAccess(name)` — the supervisor asks the seat daemon for
  the named device (`gpu`, `input0`, ...) over the seat socket
  at spawn time and passes the received fd down. This is the
  compositor's form: it gets its hardware through the seat, not
  by PID 1 opening the node directly. The seat socket is
  `/run/seat.sock` by default; a manifest's top-level
  `seat_socket` field points it elsewhere, and the `rust-init`
  `--seat-socket` flag overrides that. The request is a
  synchronous client exchange in the spawn path — the daemon
  serves one client at a time, so it answers promptly — and the
  `after` + `ready_socket` ordering is what keeps the daemon up
  before the compositor spawns.

A device that cannot be opened (missing node, a directory, no
permission) fails that service's spawn with the device path in
the error; a seat failure fails it the same way, with the device
and the seat socket named (`cannot get seat device 'gpu' from
/run/seat.sock: ...`) — a down daemon, a missing socket, an
unknown device name, or a device the daemon could not open. In
every case the service stays down until an operator starts it
(`initctl start` reports the same reason), and PID 1 is never
harmed.

What this is **not**: handle-passing is enforced, true sandboxing
is not. A service that receives fd 3 for `/dev/dri/card0` still
runs with PID 1's privileges and can open other devices itself if
it wants to. Mount namespaces, seccomp filtering, dropping
privileges, and revoking a service's own ability to open devices
are later pieces — do not mistake fd passing for a sandbox. The
seat daemon exists for the same reason: the compositor should get
its hardware through the seat socket, not by running as root.

Prove it to yourself with `fd-probe` (which reads named fds into
files):

```bash
printf 'device-bytes\n' > /tmp/my-device
printf '[[service]]\nname = "probe"\nexec = "fd-probe"\nargs = ["3", "/tmp/out"]\nrestart = "Never"\ncapabilities = ["DeviceAccess(/tmp/my-device)"]\n' > /tmp/probe.toml
cargo run --bin rust-init -- --manifest /tmp/probe.toml --no-mount
cat /tmp/out   # device-bytes
```

## Seat daemon (`rust-seat`)

`rust-seat` is the spec's seatd-style daemon (Part 2 Stage 2 +
Part 3b): it opens the GPU node and the input nodes and serves
their fds over its own Unix socket via SCM_RIGHTS, so the
compositor runs unprivileged. It is a normal supervised service —
list it in a manifest and manage it with initctl like any other:

```toml
[[service]]
name = "seat-manager"
exec = "rust-seat"
args = ["--gpu", "/dev/dri/card0", "--input", "/dev/input/event0"]
restart = "Always"
```

```bash
rust-seat [--socket <path>] [--gpu <path>] [--input <path>]... [--console <path> | --no-vt]
# defaults: socket /run/seat.sock, gpu /dev/dri/card0, no inputs, console /dev/tty0
```

Devices are named on the socket in the order given: the GPU is
`gpu`, the inputs are `input0`, `input1`, ... A client asks by
name and gets the live fd back:

```text
client -> server:  "gpu\n"
server -> client:  'D' + FD            (success)
server -> client:  "E" + <message>     (error; no fd)
```

Ask for one with `seat-request` (or the library's
`request_gpu_fd` / `request_device_fd`):

```bash
seat-request [--socket <path>] [device]   # defaults: /run/seat.sock, gpu
# received fd 7 for gpu from /run/seat.sock
```

### Sessions and switching

The daemon tracks named sessions. It starts with one session,
`seat0`, active. One session is active at a time; it holds DRM
master and the live input fds. Device requests are granted to
the active session and recorded against it.

```bash
seat-request [--socket <path>] create <name>   # new inactive session
seat-request [--socket <path>] switch <name>   # make it active
seat-request [--socket <path>] end <name>      # end it (active session falls back to seat0)
seat-request [--socket <path>] session         # active session name
seat-request [--socket <path>] sessions        # all sessions, active marked with *
```

```text
client -> server:  "switch tty1\n" | "create tty1\n" | "end tty1\n" | "session\n" | "sessions\n"
server -> client:  "O" + <message>     (success; no fd)
server -> client:  "E" + <message>     (error; no fd)
```

A switch does the full handoff: the outgoing session loses DRM
master (drop), every input node is revoked (EVIOCREVOKE) and
re-opened — the revoke kills the open file description, so the
re-open is what makes the next activation servable — and the
incoming session is made DRM master. Switching to an unknown
session is an error, never a guess; switching to the
already-active session is a no-op (the live session must not
lose its master over nothing). Ending the active session falls
back to `seat0`; ending an inactive session just removes it,
since its grants were already revoked when it was deactivated.
The default session `seat0` cannot be ended — there must always
be an active session to fall back to. Every step is recorded in
the daemon's event log (`SeatDaemon::events`), with the ioctl
outcome attached, so a switch on degraded hardware is provable
instead of assumed.

The daemon sets DRM master on the GPU node when a session is
activated (including `seat0` at startup), and on a clean
SIGTERM/SIGINT shutdown it drops master and revokes the input
fds (EVIOCREVOKE), then unlinks the socket and exits 0. A node
that cannot be opened — missing hardware, no permission, not a
real device — is a warning, never fatal: the daemon still starts
and serves the devices it does have, and a request for the
missing one gets an `E` reply naming it. That is how it is tested
here: this VM has no GPU, so the tests use `/dev/null` as the GPU
and a temp file as an input node. The ioctls on a non-device fail
gracefully (ENOTTY) rather than panicking — the same path the
daemon takes on unexpected hardware. On a stand-in the switch
still completes end to end (master drop/set fail, the revoke
fails, the re-open succeeds and the generation counter moves);
the event log records each step as degraded instead of the
daemon crashing or wedging.

### VT detection

On a real console the daemon also watches the VT: it opens
`/dev/tty0` and polls VT_GETSTATE about every 500 ms. When the
active VT changes, VT N maps to the session named `ttyN` — VT 2
activates session `tty2` when it exists. A VT with no session
is someone else's console: the daemon stays put and logs it,
it never creates a session for a VT it does not know. This is
detection only: the daemon follows switches someone else made
(`chvt`, Ctrl+Alt+Fx); it never moves the kernel VT itself (no
VT_ACTIVATE) and it does not run the VT_PROCESS acquire/release
handshake. With no console — this VM has no `/dev/tty0` — the
monitor is unavailable after one warning line and the socket
commands are the only switch path. `--console <path>` points
the monitor at a different console; `--no-vt` turns it off
entirely.

Three honest limits: clients are served one at a time,
sequentially (the spec's shape — a slow client stalls the next
one); there is no render-node flag yet (a second GPU like
`renderD128` is a future `--gpu` repeat; today a render node is
passed as a plain `DeviceAccess` capability instead); and a
session switch revokes the input fds a compositor holds — a
seat-served input fd dies on switch (EVIOCREVOKE kills the open
file description the fd refers to), so a compositor must
re-request its inputs after a switch; the GPU fd survives a
switch but loses DRM master until its session is active again.
Re-requesting on switch is the compositor's job, not the
supervisor's — the supervisor only fulfils capabilities at
spawn time.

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
the musl build came out **dynamically linked** on the development workstation
(`file` showed `dynamically linked, interpreter
/lib/ld-musl-riscv64.so.1`), and the kernel could not exec it as
`/init` (`Failed to execute /init (error -2)`) because the
interpreter does not exist in a bare initramfs. With
`+crt-static` the binary is `static-pie linked` — verify with
`file target/riscv64gc-unknown-linux-musl/release/rust-init`
before packing the initramfs. The same flag applies to the
x86_64 musl build, which is how the static link is checked here
(no RISC-V cross linker on this VM). Check **all** binaries the
same way (`rust-init`, `initctl`, `rust-seat`, `seat-request`,
`fd-probe`) — every one of them must come out static, since any
of them may end up in the initramfs.

Packing the initramfs itself is the `rust-initramfs` crate's
job (repo root): `scripts/new-rootfs.sh` makes the skeleton,
drop the static binaries into `bin/` (plus a static BusyBox
as `bin/busybox` — see `rust-initramfs/scripts/
fetch-busybox.sh`), then `rust-initramfs check` and `build`.
It refuses a rootfs whose `/init` or `/bin/sh` is missing
or dynamically linked, so the `-2` failure above is caught
on the host instead of at boot.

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
sleeper running pid=1234 restarts=0 last_exit=- waiting_on=-
compositor waiting pid=- restarts=0 last_exit=- waiting_on=seat-manager
sleeper stopped pid=- restarts=0 last_exit=signal: 9 (SIGKILL) waiting_on=-
```

`waiting_on` names the dependencies a waiting service is blocked
on (`-` when it waits for nothing — a service waiting out its
crash-loop delay, or one that is running or stopped).

`stop` terminates the service and marks it stopped, so the
restart policy does not respawn it; `start` brings it back under
a new pid. Stopping a service does not stop its dependents (see
the ordering section); starting one whose dependencies are not
ready fails naming the blocker. Exit code 0 on success, non-zero
with the server's error message on failure (unknown service,
already running, not running). The protocol is versioned postcard
(version 2 — version 1 did not carry `waiting_on` in the status
record; a version-1 client gets a clean version error instead of
garbage) over a length-prefixed frame; a bad frame, a wrong
version, or an unknown service earns an `Err` reply, never a
crash — and the server stays up afterwards.

## Running (smoke test on a dev host)

```bash
cargo run -- --manifest examples/services.toml --no-mount
```

`--no-mount` skips the Stage 0 mounts (on a dev host they would
stack mounts on the live `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp`).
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
- Capabilities, end to end: a service with a `DeviceAccess`
  capability for a temp file really receives the file's content
  on fd 3 (proven with `fd-probe`); two capabilities land on fds
  3 and 4 in manifest order; an `Other` capability consumes no fd
  number; a missing device and a directory device each fail the
  spawn with the device named, while the supervisor stays alive
  and a healthy service beside it keeps running.
- Seat-backed capabilities, end to end: the real `rust-seat`
  binary with `/dev/null` as its GPU and a temp file as its input
  node — a service with a `SeatAccess(input0)` capability really
  receives the input file's content on fd 3; `SeatAccess` and
  `DeviceAccess` in one manifest land on fds 3, 4, 5 in manifest
  order (the GPU fd reads EOF); a down seat daemon, an unknown
  device name, and a device the daemon could not open each fail
  the spawn with the device and the socket named, while the
  supervisor stays alive. Malformed `SeatAccess` entries and a
  relative `seat_socket` are rejected at manifest load.
- Seat daemon, end to end: the real `rust-seat` binary with
  `/dev/null` as its GPU and a temp file as its input node —
  a client receives a working GPU fd (reads EOF) and a working
  input fd (reads the file's exact content), an unknown device is
  an error and the daemon keeps serving, `seat-request` agrees,
  and SIGTERM shuts the daemon down cleanly with exit 0 and the
  socket unlinked. A second run with a missing GPU node still
  starts and still serves its input node.
- Malformed capabilities are rejected at manifest parse time
  (empty, `DeviceAccess()`, unbalanced parens, relative path),
  and the seat request parser rejects empty / over-long /
  non-UTF-8 requests; the DRM/input ioctls fail gracefully
  (ENOTTY) on a non-device instead of panicking.
- Dependency ordering, end to end: the real `rust-seat` binary,
  delayed a second by a shell wrapper so its socket appears
  late — the compositor reports `waiting` with
  `waiting_on=seat-manager` until the socket exists, then spawns
  on its own; a dependency whose socket never appears blocks its
  dependent indefinitely while initctl keeps answering and an
  independent service keeps running (and a manual start of the
  blocked dependent fails naming the blocker); stopping the seat
  daemon leaves the compositor running, and a compositor that
  exits while the seat is down waits instead of respawning, then
  comes back under a new pid when the seat returns. The manifest
  rejects unknown dependencies, cycles (named in full),
  duplicate names, and relative `ready_socket` paths.
- Seat sessions, in-process and end to end: the daemon starts
  with `seat0` active and DRM master set (recorded as degraded
  on the `/dev/null` stand-in); a switch from `seat0` to `tty1`
  performs the full transition in order — master dropped, input
  revoked, input re-opened with the generation counter moved,
  master set for `tty1` — and the old session's grants are
  cleared; switching to the active session is a no-op; an
  unknown session, a duplicate create, and ending the default
  session are all clean errors; ending the active session falls
  back to `seat0`. Over the real socket (VT forced off with
  `--console /nonexistent`), `seat-request` drives the same
  flow — create, switch, request a working input fd on each
  side of the switch, list sessions with the active one marked,
  unknown switch rejected — and the daemon keeps serving after
  every error.
- VT detection, without a VT: a monitor with no console node is
  unavailable and its poll says nothing; a monitor on
  `/dev/null` fails VT_GETSTATE once and disables itself; a
  fake monitor reports only real changes. A VT change is
  mapped to the `tty<N>` session in-process — VT 2 activates
  `tty2` when it exists, a VT with no session stays put and
  creates nothing.

The real mount function is deliberately *not* tested: it mutates
the mount namespace of the test process (as root it would stack
mounts on `/proc`, `/sys`, `/dev`, `/tmp`). The mount table is
tested instead; the real mounts run only as PID 1.

## Deviations from the spec prototype

Six in the PID 1 prototype, plus six in the seat layer, plus
one protocol bump, plus one for seat-backed capabilities, all
deliberate and documented in the code:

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
7. **`UnixAddr` does not exist in rustix 0.38.** The spec's §3b
   `UnixAddr::new(...)` is `SocketAddrUnix::new(...)` here, with
   `bind_unix` / `connect_unix` instead of `bind` / `connect`.
   Everything else in the spec's `serve_seat` / `request_gpu_fd`
   (socket, SEQPACKET, SCM_RIGHTS via `cmsg_space!`,
   `sendmsg` / `recvmsg`) exists in rustix 0.38 unchanged.
8. **The seat client must name the device.** The spec's server
   only ever serves one device (the GPU), so it sends the fd
   unconditionally and its client just receives. This daemon
   serves the GPU plus N input nodes, so the request names one
   (`gpu`, `input0`, ...). `request_gpu_fd` is kept as the
   spec-shaped wrapper around the general `request_device_fd`.
9. **Seat error replies carry a message.** The spec's reply is a
   single byte; an unknown device or a missing node would leave
   the client guessing. Here an error reply is `E` + a UTF-8
   message (no fd), and the client reads up to 256 bytes so the
   message survives.
10. **The seat server is one-client-at-a-time, sequentially.**
    The spec's `serve_seat` is a blocking accept loop too; this
    keeps it, with a 100 ms poll timeout on the listener so
    SIGTERM/SIGINT still shut the daemon down promptly for a
    clean teardown. DRM master is set when a session is
    activated (including `seat0` at startup), not when the
    device is opened — the event log records it like every
    later switch.
11. **Session commands extend the seat protocol.** The spec's
    protocol has only device requests; `switch` / `create` /
    `end` / `session` / `sessions` are this crate's addition,
    answered with an `O` + message reply (no fd). Old clients
    that only ever send device names are unaffected.
12. **VT detection is poll-based VT_GETSTATE, not the
    VT_PROCESS acquire/release handshake.** The daemon notices
    a switch someone else made and moves the seat session to
    match; it does not register for release/acquire signals and
    never blocks a console switch. The handshake is a later
    piece if the daemon ever needs to *drive* VT switches
    instead of following them.
13. **The control protocol is version 2.** Version 1's
    `ServiceStatus` had no `waiting_on` field; adding it changes
    the postcard wire layout, so the version bumped (and the old
    client gets a clean version error) instead of silently
    mis-decoding.
14. **Seat-backed capabilities are fulfilled by a synchronous
    seat request in the spawn path.** The spec's seat client is a
    standalone call; here the supervisor itself is the client —
    it asks the daemon for the fd while spawning the service.
    The daemon serves one client at a time, so the request
    answers promptly, and the `after` + `ready_socket` ordering
    keeps the daemon up before its dependents spawn. A down
    daemon fails that service's spawn with the socket named,
    never PID 1.

## What is NOT here yet (spec's "next" list)

- True sandboxing: the capability model passes handles down but
  does not stop a service from opening other devices itself
  (mount namespaces, seccomp, dropping privileges).
- Driving VT switches: the daemon detects VT switches and moves
  the seat session to match, but a seat `switch` does not move
  the kernel VT (no VT_ACTIVATE), and there is no VT_PROCESS
  acquire/release handshake.
- A render-node flag for split SoCs (`renderD128` alongside
  `card0`).
- FDT parsing for hardware discovery.
- A real compositor: the supervisor can now hand a service its
  seat-served fds, and the first compositor exists — the
  `rust-compositor` crate (`~/workspace/rust-os/rust-compositor/`,
  its own repo): DRM/KMS modeset, a wgpu first frame, evdev
  input, and seat-switch input re-request. It is the first real
  consumer of `SeatAccess`.
