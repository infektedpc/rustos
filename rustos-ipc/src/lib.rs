//! `rustos-ipc` — bounded per-task mailboxes (message queues) for RustOS.
//!
//! ## Why mailboxes
//!
//! The kernel (Batch 12) needed IPC between its ring-3 programs
//! with no filesystem, no fd table, one shared page table, and a
//! scheduler that already parks tasks (`Blocked` + `block` /
//! `unblock`). Of the usual mechanisms, mailboxes fit that kernel
//! best:
//!
//! * **Message queues, not pipes:** pipes need an fd table
//!   (`open`/`close` on pipe fds) that does not exist yet, and a
//!   byte stream has no message boundaries — the shell wants whole
//!   messages ("hello ipc"), not a stream to frame itself.
//! * **Not shared memory:** shared pages need a mapping syscall
//!   (`mmap`-style) plus a synchronisation primitive on top, and
//!   the single shared page table has no per-task mappings to
//!   carve a shared region out of. Messages copied through the
//!   kernel need no new mapping machinery at all.
//! * **Not a rendezvous channel:** a zero-buffer channel forces
//!   the sender and receiver to meet, so a sender blocks until
//!   the receiver runs — with a 10 ms quantum that serialises
//!   the two tasks. A bounded queue lets the sender fire and
//!   forget (hello sends once and keeps looping) while the
//!   receiver drains at its own pace.
//!
//! ## Semantics
//!
//! * One mailbox per task, addressed by pid. A mailbox exists
//!   exactly while its task exists: the kernel creates it when
//!   the task is created and drops it when the task exits or is
//!   killed — a message to a dead or unknown pid is `-ESRCH`,
//!   never a message into the void.
//! * Bounded: [`MAX_MESSAGES`] queued messages, each at most
//!   [`MAX_MSG_LEN`] bytes. A send to a full mailbox is
//!   `-EAGAIN` (the sender retries or drops — it never blocks,
//!   so a dead receiver cannot wedge a sender). A message over
//!   the length cap is `-EINVAL`.
//! * Copy semantics: the sender's bytes are copied into the
//!   kernel-owned queue on send and out into the receiver's
//!   buffer on receive. No page is ever shared between tasks,
//!   so a task cannot corrupt — or snoop on — another task's
//!   memory through IPC, and the single shared page table needs
//!   no changes.
//! * Receive is FIFO, whole-message: `try_recv` copies the
//!   oldest message out only if the caller's buffer holds all
//!   of it — a too-small buffer is `-EINVAL` and the message
//!   stays queued (it is not half-delivered). An empty mailbox
//!   is `-EAGAIN` for `try_recv`; the blocking `msg_recv`
//!   parks the caller (`Blocked` on IPC) until a send wakes it.
//! * No sender identity is delivered: `msg_recv` returns the
//!   byte count only. A future `msg_recv_from` would need the
//!   sender pid stored on the message (a one-field change here)
//!   plus a fourth syscall argument the dispatcher does not
//!   have yet (it passes exactly three).
//!
//! ## What this crate is not
//!
//! The pure model only: queues, caps, and errors, host-testable
//! with no kernel. The blocking/waking, the pid->task lookup,
//! and the syscall handlers live in the kernel
//! (`rustos-kernel/src/ipc.rs` + `src/syscall.rs`), which owns
//! the [`Mailboxes`] table behind a lock. The scheduler is the
//! one that parks and wakes tasks; this crate never touches it.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// Longest single message, in bytes. A send over this is
/// `-EINVAL`. 256 bytes holds a real sentence (the hello->shell
/// demo message is ~30) without letting one sender flood the
/// kernel heap through a queue.
pub const MAX_MSG_LEN: usize = 256;

/// Most messages queued in one mailbox. A send to a full mailbox
/// is `-EAGAIN`. 8 deep is enough for a bursty sender (hello
/// sends once) while bounding the kernel memory one task can pin
/// (8 x 256 B = 2 KiB per mailbox).
pub const MAX_MESSAGES: usize = 8;

/// One queued message: owned bytes, copied in on send and out on
/// receive (see the module docs — no page is ever shared).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    bytes: Vec<u8>,
}

impl Message {
    /// The message payload.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Payload length in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True when the payload is empty (cannot happen through
    /// `send` — zero-length sends are `-EINVAL` — but the type
    /// does not forbid it).
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Why a `send` failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// No mailbox for the destination pid (unknown or dead task).
    /// The kernel reports `-ESRCH`.
    NoReceiver,
    /// The destination mailbox is full (`MAX_MESSAGES` queued).
    /// The kernel reports `-EAGAIN`.
    Full,
    /// The message is over [`MAX_MSG_LEN`] bytes (or empty).
    /// The kernel reports `-EINVAL`.
    TooLong,
}

/// Why a `try_recv` failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvError {
    /// The mailbox is empty. The kernel reports `-EAGAIN`
    /// (`try_recv`) or blocks (`recv`).
    Empty,
    /// The oldest message is longer than the caller's buffer.
    /// The message stays queued, unconsumed. The kernel reports
    /// `-EINVAL`.
    TooSmall,
    /// No mailbox for this pid (the caller's task has no mailbox —
    /// cannot happen for a live task; defensive only). The kernel
    /// reports `-ESRCH`.
    NoMailbox,
}

/// One task's mailbox: a FIFO queue of whole messages, bounded
/// by [`MAX_MESSAGES`] x [`MAX_MSG_LEN`].
#[derive(Debug, Default)]
pub struct Mailbox {
    queue: VecDeque<Message>,
}

impl Mailbox {
    /// An empty mailbox.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `bytes` as one message. Error precedence is the
    /// caller's fault first: `TooLong` (bad argument) beats
    /// `Full` (a state the caller can retry) — a program passing
    /// a 300-byte message to a full mailbox learns its own bug,
    /// not the mailbox's state.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        if bytes.is_empty() || bytes.len() > MAX_MSG_LEN {
            return Err(SendError::TooLong);
        }
        if self.queue.len() >= MAX_MESSAGES {
            return Err(SendError::Full);
        }
        self.queue.push_back(Message {
            bytes: bytes.to_vec(),
        });
        Ok(())
    }

    /// Take the oldest message, if any.
    pub fn recv(&mut self) -> Option<Message> {
        self.queue.pop_front()
    }

    /// Messages currently queued.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// True when nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// True when no more messages fit.
    pub fn is_full(&self) -> bool {
        self.queue.len() >= MAX_MESSAGES
    }
}

/// The per-pid mailbox table: one [`Mailbox`] per live task.
/// The kernel owns one of these behind a lock and creates/drops
/// mailboxes as tasks are created/destroyed, so a mailbox exists
/// exactly while its task does.
#[derive(Debug, Default)]
pub struct Mailboxes {
    table: Vec<(u32, Mailbox)>,
}

impl Mailboxes {
    /// An empty table (no tasks, no mailboxes). `const` so the
    /// kernel can own its table in a `static` (Batch 12).
    pub const fn new() -> Self {
        Self { table: Vec::new() }
    }

    /// Create a mailbox for `pid`. Returns false when one already
    /// exists (idempotent — the kernel's boot self-test creates
    /// pid 0's mailbox before `init_tasks` creates it again).
    pub fn create(&mut self, pid: u32) -> bool {
        if self.exists(pid) {
            return false;
        }
        self.table.push((pid, Mailbox::new()));
        true
    }

    /// Drop `pid`'s mailbox and any messages still queued in it.
    /// Returns false when there was no mailbox.
    pub fn drop(&mut self, pid: u32) -> bool {
        match self.table.iter().position(|(p, _)| *p == pid) {
            Some(i) => {
                self.table.remove(i);
                true
            }
            None => false,
        }
    }

    /// True when `pid` has a mailbox (i.e. the task exists, from
    /// IPC's point of view).
    pub fn exists(&self, pid: u32) -> bool {
        self.table.iter().any(|(p, _)| *p == pid)
    }

    /// Send `bytes` to `pid`'s mailbox. Error precedence: the
    /// message's own validity first (`TooLong`), then the
    /// destination (`NoReceiver`), then the queue state (`Full`).
    pub fn send_to(&mut self, dst: u32, bytes: &[u8]) -> Result<(), SendError> {
        if bytes.is_empty() || bytes.len() > MAX_MSG_LEN {
            return Err(SendError::TooLong);
        }
        let Some((_, mbox)) = self.table.iter_mut().find(|(p, _)| *p == dst) else {
            return Err(SendError::NoReceiver);
        };
        mbox.send(bytes)
    }

    /// Copy the oldest message out of `pid`'s mailbox into `buf`.
    /// A too-small buffer is an error and the message stays
    /// queued; an empty mailbox is `Empty`; no mailbox is
    /// `NoMailbox`.
    pub fn try_recv(&mut self, pid: u32, buf: &mut [u8]) -> Result<usize, RecvError> {
        let Some((_, mbox)) = self.table.iter_mut().find(|(p, _)| *p == pid) else {
            return Err(RecvError::NoMailbox);
        };
        let Some(msg) = mbox.queue.front() else {
            return Err(RecvError::Empty);
        };
        if msg.len() > buf.len() {
            return Err(RecvError::TooSmall);
        }
        let msg = mbox.queue.pop_front().expect("front() was Some");
        buf[..msg.len()].copy_from_slice(&msg.bytes);
        Ok(msg.len())
    }

    /// Messages queued in `pid`'s mailbox, or `None` when the pid
    /// has no mailbox.
    pub fn len(&self, pid: u32) -> Option<usize> {
        self.table
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, m)| m.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_is_fifo_and_whole_message() {
        let mut m = Mailbox::new();
        assert!(m.is_empty());
        m.send(b"one").unwrap();
        m.send(b"two").unwrap();
        m.send(b"three").unwrap();
        assert_eq!(m.len(), 3);
        assert!(!m.is_full());
        assert_eq!(m.recv().unwrap().as_bytes(), b"one");
        assert_eq!(m.recv().unwrap().as_bytes(), b"two");
        assert_eq!(m.recv().unwrap().as_bytes(), b"three");
        assert_eq!(m.recv(), None);
        assert!(m.is_empty());
    }

    #[test]
    fn mailbox_cap_is_eight_and_full_is_eagain_not_a_block() {
        // The cap is a queue bound, not a rendezvous: the 9th
        // send fails at once (the kernel reports -EAGAIN) instead
        // of parking the sender — a dead receiver must never wedge
        // a sender.
        let mut m = Mailbox::new();
        for i in 0..MAX_MESSAGES {
            m.send(&[i as u8]).unwrap();
        }
        assert!(m.is_full());
        assert_eq!(m.len(), MAX_MESSAGES);
        assert_eq!(m.send(b"ninth"), Err(SendError::Full));
        // Draining one slot admits exactly one more send.
        assert_eq!(m.recv().unwrap().as_bytes(), &[0]);
        m.send(b"ninth").unwrap();
        assert_eq!(m.len(), MAX_MESSAGES);
    }

    #[test]
    fn message_length_cap_is_256() {
        let mut m = Mailbox::new();
        assert_eq!(m.send(&[b'x'; MAX_MSG_LEN]), Ok(()));
        assert_eq!(m.send(&[b'x'; MAX_MSG_LEN + 1]), Err(SendError::TooLong));
        assert_eq!(m.send(b""), Err(SendError::TooLong));
        // The rejected sends queued nothing.
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn mailboxes_route_by_pid_and_drop_with_the_task() {
        let mut t = Mailboxes::new();
        assert!(t.create(2));
        assert!(t.create(3));
        assert!(!t.create(2)); // idempotent: already exists
        assert!(t.exists(2));
        assert!(!t.exists(9));
        t.send_to(3, b"hello ipc").unwrap();
        assert_eq!(t.len(3), Some(1));
        assert_eq!(t.len(2), Some(0));
        assert_eq!(t.len(9), None);
        // Unknown pid: NoReceiver, and the bytes go nowhere.
        assert_eq!(t.send_to(9, b"lost"), Err(SendError::NoReceiver));
        // Drop the receiver: its queued message dies with it, and
        // later sends report NoReceiver.
        assert!(t.drop(3));
        assert!(!t.exists(3));
        assert_eq!(t.len(3), None);
        assert_eq!(t.send_to(3, b"late"), Err(SendError::NoReceiver));
        assert!(!t.drop(3)); // dropping twice is a no-op
        // The other mailbox is untouched.
        assert!(t.exists(2));
    }

    #[test]
    fn send_error_precedence_is_length_then_receiver_then_full() {
        let mut t = Mailboxes::new();
        t.create(2);
        for _ in 0..MAX_MESSAGES {
            t.send_to(2, b"x").unwrap();
        }
        // Too long beats everything (even a full mailbox and an
        // unknown pid): the caller's own argument is wrong.
        assert_eq!(
            t.send_to(2, &[b'x'; MAX_MSG_LEN + 1]),
            Err(SendError::TooLong)
        );
        assert_eq!(
            t.send_to(99, &[b'x'; MAX_MSG_LEN + 1]),
            Err(SendError::TooLong)
        );
        // Unknown pid beats full: the destination does not exist.
        assert_eq!(t.send_to(99, b"x"), Err(SendError::NoReceiver));
        // A valid message to a full mailbox is Full.
        assert_eq!(t.send_to(2, b"x"), Err(SendError::Full));
    }

    #[test]
    fn try_recv_copies_whole_messages_and_keeps_too_big_ones() {
        let mut t = Mailboxes::new();
        t.create(3);
        // Empty: Empty, nothing consumed.
        let mut buf = [0u8; 16];
        assert_eq!(t.try_recv(3, &mut buf), Err(RecvError::Empty));
        // No mailbox at all: NoMailbox, not Empty.
        assert_eq!(t.try_recv(9, &mut buf), Err(RecvError::NoMailbox));
        t.send_to(3, b"hello").unwrap();
        t.send_to(3, b"bye").unwrap();
        // Too-small buffer: TooSmall, and the message stays queued
        // (the next call with room gets it — no half-delivery).
        let mut small = [0u8; 3];
        assert_eq!(t.try_recv(3, &mut small), Err(RecvError::TooSmall));
        assert_eq!(t.len(3), Some(2));
        assert_eq!(t.try_recv(3, &mut buf), Ok(5));
        assert_eq!(&buf[..5], b"hello");
        assert_eq!(t.try_recv(3, &mut buf), Ok(3));
        assert_eq!(&buf[..3], b"bye");
        assert_eq!(t.try_recv(3, &mut buf), Err(RecvError::Empty));
    }
}
