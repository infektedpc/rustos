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
- **Capability enforcement** — a service's `DeviceAccess`
  capabilities are real: PID 1 opens each listed device and passes
  the fd down at a fixed number (fds 3, 4, 5, ... in manifest
  order). A missing device fails that service's spawn with a clear
  error, never PID 1.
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
  `name`, `exec`, `args`, `after`, `restart`, `capabilities`).
- `src/mounts.rs` — Stage 0 mount table + `mount_virtual_filesystems`.
- `src/protocol.rs` — versioned postcard control messages + the
  length-prefixed framing (protocol version 1).
- `src/control.rs` — initctl Unix-socket server (non-blocking,
  incremental frames, one command per connection) + the shared
  framed-reply reader the client uses.
- `src/seat.rs` — seat daemon library (spec Part 3b): device
  registry, DRM master / EVIOCREVOKE ioctls, the seat socket
  protocol, the `SeatDaemon` server, and the `request_gpu_fd` /
  `request_device_fd` client.
- `src/signals.rs` — signalfd setup, draining, and signal → action mapping.
- `src/supervisor.rs` — `Supervisor`: spawn, reap, restart policies,
  crash-loop delay, shutdown, capability fd passing at spawn, plus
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
[[service]]
name = "compositor"
exec = "/bin/my-compositor"
after = ["seat-manager"]
restart = "OnFailure"
capabilities = ["DeviceAccess(/dev/dri/card0)"]
```

`after` is recorded for dependency ordering (a later piece);
services currently spawn in manifest order. `capabilities` are
**enforced** (spec Part 1 item 3) — see below. A malformed
capability entry (`DeviceAccess()` empty, unbalanced parens, a
relative path, or an empty string) fails the whole manifest load
with the bad entry named, so the supervisor never starts with a
capability it cannot honour.

## Capabilities — what is enforced, and the boundary

Every `DeviceAccess(path)` entry of a service is opened by PID 1
(read-write) and passed down to the child at a fixed fd number:
the entries, in manifest order, land on fds **3, 4, 5, ...** (fds
0/1/2 stay stdio). `Other` entries are recorded only — they take
no fd and consume no number. A device that cannot be opened (missing
node, a directory, no permission) fails that service's spawn with
the device path in the error (`initctl start` reports the same
reason); the service stays down until an operator starts it, and
PID 1 is never harmed.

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
rust-seat [--socket <path>] [--gpu <path>] [--input <path>]...
# defaults: socket /run/seat.sock, gpu /dev/dri/card0, no inputs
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

The daemon sets DRM master on the GPU node after opening it, and
on a clean SIGTERM/SIGINT shutdown it drops master and revokes
the input fds (EVIOCREVOKE), then unlinks the socket and exits 0.
A node that cannot be opened — missing hardware, no permission,
not a real device — is a warning, never fatal: the daemon still
starts and serves the devices it does have, and a request for the
missing one gets an `E` reply naming it. That is how it is tested
here: this VM has no GPU, so the tests use `/dev/null` as the GPU
and a temp file as an input node. The ioctls on a non-device fail
gracefully (ENOTTY) rather than panicking — the same path the
daemon takes on unexpected hardware.

Two honest limits: clients are served one at a time, sequentially
(the spec's shape — a slow client stalls the next one, and there
is no VT-switch session state machine yet), and there is no
render-node flag yet (a second GPU like `renderD128` is a future
`--gpu` repeat; today a render node is passed as a plain
`DeviceAccess` capability instead).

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
(no RISC-V cross linker on this VM). Check **all** binaries the
same way (`rust-init`, `initctl`, `rust-seat`, `seat-request`,
`fd-probe`) — every one of them must come out static, since any
of them may end up in the initramfs.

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
- Capabilities, end to end: a service with a `DeviceAccess`
  capability for a temp file really receives the file's content
  on fd 3 (proven with `fd-probe`); two capabilities land on fds
  3 and 4 in manifest order; an `Other` capability consumes no fd
  number; a missing device and a directory device each fail the
  spawn with the device named, while the supervisor stays alive
  and a healthy service beside it keeps running.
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

The real mount function is deliberately *not* tested: it mutates
the mount namespace of the test process (as root it would stack
mounts on `/proc`, `/sys`, `/dev`, `/tmp`). The mount table is
tested instead; the real mounts run only as PID 1.

## Deviations from the spec prototype

Six in the PID 1 prototype, plus four in the seat layer, all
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
    clean teardown. There is no VT-switch session state machine
    yet — `drop_drm_master` / `revoke_input` run at shutdown,
    not on a VT switch.

## What is NOT here yet (spec's "next" list)

- Dependency ordering & readiness (wait until seatd creates its
  Unix socket before spawning the compositor).
- True sandboxing: the capability model passes handles down but
  does not stop a service from opening other devices itself
  (mount namespaces, seccomp, dropping privileges).
- VT switching / session management for the seat daemon.
- A render-node flag for split SoCs (`renderD128` alongside
  `card0`).
- FDT parsing for hardware discovery.
