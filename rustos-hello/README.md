# rustos-hello — first RustOS userspace program

A real program that runs in ring 3 under the RustOS kernel: it prints
a greeting (a real `write` syscall from ring 3), prints its real pid
(`getpid`), loops yielding (proving the timer preempts it like any
other task), and exits cleanly after 2000 runs (proving `exit` from
ring 3 terminates just that task).

## Layout

- `src/lib.rs` — the program logic (`run`): host-testable through a
  `MockBackend`, no real syscall is ever executed on the host.
- `src/bin/hello.rs` — the freestanding entry point: `_start` reads
  the `StartInfo` (heap region) the kernel placed on the initial user
  stack and calls `rustos_libc::start`; panic handler exits(1).
- `linker.ld` — links the program at `0x400000` (`USER_CODE_BASE`),
  the address the kernel maps it at. `ENTRY(_start)`.

## Build

```sh
cargo build        # x86_64-unknown-none (see .cargo/config.toml)
```

The ELF lands at `target/x86_64-unknown-none/debug/hello`. The kernel
embeds it (see `rustos-kernel/build.rs`) and loads it with the
`rustos-process` ELF parser; `rustos-build build` builds this repo
before the kernel so the ELF is always there.

Host tests:

```sh
cargo test --target x86_64-unknown-linux-gnu
```

## Syscalls

The program uses `DefaultBackend` — the `syscall` instruction since
Batch 11 wired the kernel's MSR entry. `Int80Backend` (`int 0x80`)
is the fallback behind libc's `int80-backend` feature; the kernel
serves both paths through the same dispatcher.

## Boot output to expect

```
task: pid 2 name=hello state=Ready stack ... (user)
hello from userspace (pid 2)
hello: run 100 (pid 2)      (~2 s cadence, interleaved with the worker)
...
hello: run 2000 (pid 2)
syscall: pid 2 exited with code 0
```

The kernel keeps running (worker + uptime) after the exit.
