# rustos-ipc

Bounded per-task mailboxes (message queues) for RustOS
inter-process communication.

## Why mailboxes

The kernel (Batch 12) needed IPC between its ring-3 programs
with no filesystem, no fd table, one shared page table, and a
scheduler that already parks tasks (`Blocked` + `block` /
`unblock`). Of the usual mechanisms, mailboxes fit that kernel
best:

- **Message queues, not pipes:** pipes need an fd table
  (`open`/`close` on pipe fds) that does not exist yet, and a
  byte stream has no message boundaries — the shell wants whole
  messages, not a stream to frame itself.
- **Not shared memory:** shared pages need a mapping syscall
  (`mmap`-style) plus a synchronisation primitive on top, and
  the single shared page table has no per-task mappings to carve
  a shared region out of. Messages copied through the kernel
  need no new mapping machinery at all.
- **Not a rendezvous channel:** a zero-buffer channel forces the
  sender and receiver to meet, so a sender blocks until the
  receiver runs — with a 10 ms quantum that serialises the two
  tasks. A bounded queue lets the sender fire and forget while
  the receiver drains at its own pace.

## Semantics

- One mailbox per task, addressed by pid. A mailbox exists
  exactly while its task exists: the kernel creates it when the
  task is created and drops it when the task exits or is killed
  — a message to a dead or unknown pid is `-ESRCH`, never a
  message into the void.
- Bounded: 8 queued messages, each at most 256 bytes. A send to
  a full mailbox is `-EAGAIN` (the sender retries or drops — it
  never blocks, so a dead receiver cannot wedge a sender). A
  message over the length cap is `-EINVAL`.
- Copy semantics: the sender's bytes are copied into the
  kernel-owned queue on send and out into the receiver's buffer
  on receive. No page is ever shared between tasks, so a task
  cannot corrupt — or snoop on — another task's memory through
  IPC, and the single shared page table needs no changes.
- Receive is FIFO, whole-message: `try_recv` copies the oldest
  message out only if the caller's buffer holds all of it — a
  too-small buffer is `-EINVAL` and the message stays queued.
  An empty mailbox is `-EAGAIN` for `try_recv`; the blocking
  `msg_recv` parks the caller until a send wakes it.
- No sender identity is delivered: `msg_recv` returns the byte
  count only. A future `msg_recv_from` would need the sender pid
  stored on the message plus a fourth syscall argument the
  dispatcher does not have yet (it passes exactly three).

## Wiring

This crate is the pure model only: queues, caps, and errors,
host-testable with no kernel. The blocking/waking, the
pid->task lookup, and the syscall handlers live in the kernel
(`rustos-kernel/src/ipc.rs` + `src/syscall.rs`), which owns the
`Mailboxes` table behind a lock. The scheduler is the one that
parks and wakes tasks; this crate never touches it.

The syscalls (numbers in `rustos-syscall`):

| number | name | signature |
|--------|------|-----------|
| 1001 | `msg_send` | `msg_send(dst_pid, buf, len)` |
| 1002 | `msg_recv` | `msg_recv(buf, len)` — blocks |
| 1003 | `msg_try_recv` | `msg_try_recv(buf, len)` — `-EAGAIN` when empty |

## Tests

`cargo test` — FIFO order, the 8-message cap, the 256-byte cap,
routing by pid, drop-with-task, error precedence, whole-message
receive with a too-small buffer keeping the message queued.
