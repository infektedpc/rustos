# rustos-init — RustOS userspace init / service manager

The first userspace program (pid 2): the kernel loads it, and init
starts everything else — the shell and hello — through the `spawn`
syscall, then supervises them until the machine stops.

## Layout

- `src/lib.rs` — the program logic (`run`, `spawn_all`,
  `handle_notification`, `parse_exit_notification`): host-testable
  through a `MockBackend`, no real syscall is ever executed on the
  host.
- `src/bin/init.rs` — the freestanding entry point: `_start` reads
  the `StartInfo` (heap region) the kernel placed on the initial user
  stack and calls `rustos_libc::start`; panic handler exits(1).
- `linker.ld` — links the program at `0xC00000` (`INIT_CODE_BASE`),
  the address the kernel maps it at. `ENTRY(_start)`.

## Build

```sh
cargo build        # x86_64-unknown-none (see .cargo/config.toml)
```

The ELF lands at `target/x86_64-unknown-none/debug/init`. The kernel
embeds it (see `rustos-kernel/build.rs`) and loads it with the
`rustos-process` ELF parser; `rustos-build build` builds this repo
before the kernel so the ELF is always there.

Host tests:

```sh
cargo test --target x86_64-unknown-linux-gnu
```

## Pid numbering

Boot order is idle 0, worker 1, **init 2**. Init spawns the shell
FIRST and hello second, so the shell keeps pid 3 and hello takes
pid 4: hello's one IPC message goes to pid 3 (its hardcoded
`SHELL_PID`), and the Batch 12 exchange works exactly as before,
with hello's message now carrying its real pid.

## Supervision

There is no `wait` yet (syscall 61 still answers `-ENOSYS`).
Instead the kernel sends init a mailbox message whenever a user
task exits or is killed by a fault:

```text
exit <pid> <code>
```

Init blocks in `msg_recv` for those notifications — one blocking
call covers every child. A clean exit (code 0 — hello exits 0
after ~40 s by design) is logged and NOT restarted. A fault
(code -1) or a non-zero exit is logged and the service is
restarted, up to 5 times; after that init logs that the service
failed too often and leaves it down.

## Syscalls

The program uses `DefaultBackend` — the `syscall` instruction since
Batch 11 wired the kernel's MSR entry. `Int80Backend` (`int 0x80`)
is the fallback behind libc's `int80-backend` feature; the kernel
serves both paths through the same dispatcher.

## Boot output to expect

```text
userspace: init loaded: entry=0xc00000 user_rsp=0xffffe8 segments=4 heap=0x1200000+0x10000
task: pid 2 name=init state=Ready (user) entry=0xc00000 user_rsp=0xffffe8 kstack ...
init: running as pid 2
init: starting sh
userspace: sh loaded: entry=0x800000 user_rsp=0xbfffe8 segments=4 heap=0x1100000+0x10000
task: pid 3 name=sh state=Ready (user) entry=0x800000 user_rsp=0xbfffe8 kstack ...
init: sh pid 3
init: starting hello
userspace: hello loaded: entry=0x400000 user_rsp=0x7fffe8 segments=4 heap=0x1000000+0x10000
task: pid 4 name=hello state=Ready (user) entry=0x400000 user_rsp=0x7fffe8 kstack ...
init: hello pid 4
init: supervising 2 services
hello from userspace (pid 4)
hello: sent 16 bytes to pid 3
ipc: hello from pid 4
rustos>
```

After ~40 s, hello exits cleanly and init logs it without restarting:

```text
syscall: pid 4 exited with code 0
init: hello exited (code 0)
```
