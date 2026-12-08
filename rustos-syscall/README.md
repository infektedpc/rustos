# rustos-syscall

The RustOS syscall ABI: the single source of truth for syscall
numbers, error codes, and the dispatch-table shape, shared by the
kernel, `rustos-libc`, and `rustos-process`.

Before Batch 12 the numbers lived in two places
(`rustos-process/src/syscall.rs` and `rustos-libc/src/syscall.rs`),
verified identical by hand. A drift would silently break every
userspace program. Now there is one definition, and the other
crates re-export it.

## Numbers

Low numbers are Linux's (`read` 0, `write` 1, `open` 2, `close` 3,
`yield` 24, `getpid` 39, `spawn` 57 — the `fork` slot, RustOS has
no `fork` yet — `exit` 60, `wait` 61). RustOS-private syscalls
live at 1000 and up: `uptime` 1000 (Batch 9), and the IPC calls
(Batch 12):

| number | name | signature |
|--------|------|-----------|
| 1001 | `msg_send` | `msg_send(dst_pid, buf, len)` -> bytes sent |
| 1002 | `msg_recv` | `msg_recv(buf, len)` -> bytes received (blocks) |
| 1003 | `msg_try_recv` | `msg_try_recv(buf, len)` -> bytes, or `-EAGAIN` |

Register convention (both entry paths, `int 0x80` and the
`syscall` instruction): `rax` = number, `rdi` = a0, `rsi` = a1,
`rdx` = a2, result in `rax`, negative errno on error.

## The dispatch table

The kernel dispatches through a static table, not a `match`: one
row per syscall — `(number, name, handler)` — sorted by number,
looked up with `lookup` (binary search). A new syscall slots in
by adding one row and one handler function. `SyscallHandler` is
generic over the devices type so the kernel's table can use its
own `SyscallDevices` trait object while the table shape stays
here.

## Errors

The kernel returns a negative errno in `rax` (Linux convention):
`-3` ESRCH (no such process), `-9` EBADF, `-11` EAGAIN,
`-14` EFAULT, `-22` EINVAL, `-38` ENOSYS. The typed `Error` lives
in `rustos-libc`; the raw values live here so the kernel and the
tests agree on them.

## Tests

`cargo test` — numbers pinned, names/table sorted and agreeing,
table lookup finds and misses.
