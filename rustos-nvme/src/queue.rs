//! Submission and completion queue rings (NVMe base spec 1.4, ch. 4).
//!
//! A queue pair is one submission queue (SQ, 64-byte entries) and one
//! completion queue (CQ, 16-byte entries). The host writes a command
//! into the SQ, advances the tail, and rings the SQ doorbell; the
//! controller writes a completion into the CQ, and the host reads it,
//! advances the head, and rings the CQ doorbell.
//!
//! The phase bit is how the host tells a new completion from a stale
//! one: the controller sets the phase tag to the CQ's current phase
//! when it writes an entry, and the host flips its expected phase
//! each time the head wraps around the ring.

use crate::NvmeError;
use alloc::vec::Vec;

/// Bytes in one submission-queue entry.
pub const SQ_ENTRY_SIZE: usize = 64;
/// Bytes in one completion-queue entry.
pub const CQ_ENTRY_SIZE: usize = 16;
/// Largest queue this driver ever asks for (the spec allows up to
/// 64 Ki entries, but 64 is plenty for a first driver).
pub const DEFAULT_QUEUE_SIZE: u16 = 64;

/// A parsed completion-queue entry (16 bytes on the wire).
///
/// Wire layout: DW0 = command-specific result, DW1 = reserved,
/// DW2 = SQ head pointer (low 16) | SQ identifier (high 16),
/// DW3 = command identifier (low 16) | status word (high 16).
/// The status word is: bit 0 = phase tag, bits 10:1 = status field
/// (low 8 bits = status code, high 3 bits = status-code type).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    /// DW0: command-specific result (e.g. namespace size for Identify).
    pub result: u32,
    /// SQ head pointer at the time the completion was written.
    pub sq_head: u16,
    /// SQ that the completed command was submitted on.
    pub sq_id: u16,
    /// Command identifier, matching the submitted command.
    pub cid: u16,
    /// Phase tag of this entry.
    pub phase: bool,
    /// Status code (0 = success; 0x0B = LBA out of range, ...).
    pub status_code: u8,
    /// Status-code type (0 = generic, 1 = command-specific, 2 = media).
    pub status_type: u8,
}

impl Completion {
    /// A successful completion for `cid`.
    pub fn success(cid: u16, sq_head: u16, sq_id: u16, phase: bool) -> Self {
        Self { result: 0, sq_head, sq_id, cid, phase, status_code: 0, status_type: 0 }
    }

    /// True when the command succeeded (status code 0, type 0).
    pub fn is_success(&self) -> bool {
        self.status_code == 0 && self.status_type == 0
    }

    /// Parse the 16-byte wire format.
    pub fn from_bytes(bytes: &[u8; CQ_ENTRY_SIZE]) -> Self {
        let dw0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let dw2 = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let dw3 = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let status = (dw3 >> 16) as u16;
        let field = (status >> 1) & 0x7FF;
        Self {
            result: dw0,
            sq_head: (dw2 & 0xFFFF) as u16,
            sq_id: (dw2 >> 16) as u16,
            cid: (dw3 & 0xFFFF) as u16,
            phase: status & 1 != 0,
            status_code: (field & 0xFF) as u8,
            status_type: (field >> 8) as u8,
        }
    }

    /// Serialise to the 16-byte wire format (phase = `self.phase`).
    pub fn to_bytes(&self) -> [u8; CQ_ENTRY_SIZE] {
        let mut out = [0u8; CQ_ENTRY_SIZE];
        out[0..4].copy_from_slice(&self.result.to_le_bytes());
        let dw2 = (self.sq_head as u32) | ((self.sq_id as u32) << 16);
        out[8..12].copy_from_slice(&dw2.to_le_bytes());
        let field = ((self.status_type as u16) << 8) | self.status_code as u16;
        let status = ((field << 1) | self.phase as u16) as u32;
        let dw3 = (self.cid as u32) | (status << 16);
        out[12..16].copy_from_slice(&dw3.to_le_bytes());
        out
    }
}

/// A submission queue: a ring of 64-byte command entries.
///
/// The driver (producer) writes at `tail`; the controller (consumer)
/// reads at `head`. One slot is always left empty so full and empty
/// are distinguishable.
pub struct SubmissionQueue {
    /// Queue identifier (0 = admin).
    pub id: u16,
    entries: Vec<[u8; SQ_ENTRY_SIZE]>,
    /// Next slot the controller will read.
    pub head: u16,
    /// Next slot the driver will write.
    pub tail: u16,
    /// Ring size in entries.
    pub size: u16,
}

impl SubmissionQueue {
    pub fn new(id: u16, size: u16) -> Self {
        let size = size.max(2);
        Self { id, entries: alloc::vec![[0u8; SQ_ENTRY_SIZE]; size as usize], head: 0, tail: 0, size }
    }

    pub fn len(&self) -> usize {
        (self.tail as usize + self.size as usize - self.head as usize) % self.size as usize
    }

    pub fn is_empty(&self) -> bool {
        self.head == self.tail
    }

    pub fn is_full(&self) -> bool {
        (self.tail + 1) % self.size == self.head
    }

    /// Enqueue a command. Errs with `QueueFull` when no slot is free.
    pub fn push(&mut self, entry: [u8; SQ_ENTRY_SIZE]) -> Result<(), NvmeError> {
        if self.is_full() {
            return Err(NvmeError::QueueFull);
        }
        self.entries[self.tail as usize] = entry;
        self.tail = (self.tail + 1) % self.size;
        Ok(())
    }

    /// What a (mock) controller reads: the next entry, or `None` when
    /// the queue is empty. Advances `head`.
    pub fn pop_for_controller(&mut self) -> Option<[u8; SQ_ENTRY_SIZE]> {
        if self.is_empty() {
            return None;
        }
        let entry = self.entries[self.head as usize];
        self.head = (self.head + 1) % self.size;
        Some(entry)
    }
}

/// A completion queue: a ring of 16-byte completion entries.
///
/// The controller (producer) writes at `head` with the current phase
/// tag; the driver (consumer) reads at `head` too — the phase bit is
/// what distinguishes a fresh entry from the previous lap's stale
/// one. `phase` starts `true` (the spec's initial phase is 1) and
/// flips every time the head wraps.
pub struct CompletionQueue {
    /// Queue identifier (0 = admin).
    pub id: u16,
    entries: Vec<[u8; CQ_ENTRY_SIZE]>,
    /// Next slot the driver will read.
    pub head: u16,
    /// Phase tag a fresh entry must carry to be valid.
    pub phase: bool,
    /// Ring size in entries.
    pub size: u16,
    /// Next slot the controller will write (write-side pointer).
    write_head: u16,
    /// Phase tag the controller stamps on the next entry it writes.
    write_phase_flag: bool,
}

impl CompletionQueue {
    pub fn new(id: u16, size: u16) -> Self {
        let size = size.max(2);
        Self {
            id,
            entries: alloc::vec![[0u8; CQ_ENTRY_SIZE]; size as usize],
            head: 0,
            phase: true,
            size,
            write_head: 0,
            write_phase_flag: true,
        }
    }

    /// What a (mock) controller writes: store `completion` at the
    /// current write position with the current phase tag, advancing
    /// the write pointer (tracked separately from the read head).
    /// This test helper keeps the write pointer in `write_head`.
    pub fn push_completion(&mut self, completion: Completion) {
        let mut c = completion;
        c.phase = self.write_phase();
        let slot = self.write_head as usize;
        self.entries[slot] = c.to_bytes();
        self.write_head = (self.write_head + 1) % self.size;
        if self.write_head == 0 {
            self.write_phase_flag = !self.write_phase_flag;
        }
    }

    /// Read the next completion, or `None` if the entry at `head`
    /// does not carry the expected phase (i.e. no new completion).
    /// Advances `head`; flips the expected phase on wrap.
    pub fn pop(&mut self) -> Option<Completion> {
        let entry = Completion::from_bytes(&self.entries[self.head as usize]);
        if entry.phase != self.phase {
            return None;
        }
        self.head = (self.head + 1) % self.size;
        if self.head == 0 {
            self.phase = !self.phase;
        }
        Some(entry)
    }

    fn write_phase(&self) -> bool {
        self.write_phase_flag
    }
}

/// A submission + completion queue pair.
pub struct QueuePair {
    pub sq: SubmissionQueue,
    pub cq: CompletionQueue,
}

impl QueuePair {
    pub fn new(id: u16, size: u16) -> Self {
        Self { sq: SubmissionQueue::new(id, size), cq: CompletionQueue::new(id, size) }
    }

    /// Submit a command: enqueue it and return the new tail pointer
    /// (the value to ring the SQ doorbell with).
    pub fn submit(&mut self, entry: [u8; SQ_ENTRY_SIZE]) -> Result<u16, NvmeError> {
        self.sq.push(entry)?;
        Ok(self.sq.tail)
    }

    /// Poll for a completion. Returns the completion and the new head
    /// pointer (the value to ring the CQ doorbell with).
    pub fn poll(&mut self) -> Option<(Completion, u16)> {
        let c = self.cq.pop()?;
        Some((c, self.cq.head))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_wire_roundtrip() {
        let c = Completion {
            result: 0x1234,
            sq_head: 7,
            sq_id: 1,
            cid: 42,
            phase: true,
            status_code: 0x0B,
            status_type: 2,
        };
        let bytes = c.to_bytes();
        let back = Completion::from_bytes(&bytes);
        assert_eq!(back, c);
        assert!(!back.is_success());
        assert_eq!(Completion::success(3, 0, 0, true).is_success(), true);
    }

    #[test]
    fn completion_status_field_layout() {
        // Status word 0x0515: phase 1, field (0x0515 >> 1) = 0x28A,
        // sc = 0x8A, sct = 0x2.
        let mut bytes = [0u8; 16];
        bytes[12..16].copy_from_slice(&((0x0515u32) << 16 | 9u32).to_le_bytes());
        let c = Completion::from_bytes(&bytes);
        assert_eq!(c.cid, 9);
        assert!(c.phase);
        assert_eq!(c.status_code, 0x8A);
        assert_eq!(c.status_type, 2);
    }

    #[test]
    fn sq_push_pop_and_full() {
        let mut sq = SubmissionQueue::new(0, 4);
        assert!(sq.is_empty());
        assert_eq!(sq.len(), 0);
        let mut e = [0u8; 64];
        e[0] = 0x02;
        assert!(sq.push(e).is_ok());
        assert!(sq.push(e).is_ok());
        assert!(sq.push(e).is_ok());
        // 4 slots, one kept empty: the 4th push fails.
        assert_eq!(sq.push(e), Err(NvmeError::QueueFull));
        assert_eq!(sq.len(), 3);
        assert_eq!(sq.pop_for_controller().unwrap()[0], 0x02);
        assert_eq!(sq.len(), 2);
        assert!(sq.push(e).is_ok());
        assert!(sq.pop_for_controller().is_some());
        assert!(sq.pop_for_controller().is_some());
        assert!(sq.pop_for_controller().is_some());
        assert!(sq.pop_for_controller().is_none());
    }

    #[test]
    fn cq_phase_bit_flips_on_wrap() {
        let mut cq = CompletionQueue::new(0, 4);
        // Nothing completed yet: stale zero entries have phase 0,
        // expected phase is 1.
        assert!(cq.pop().is_none());
        cq.push_completion(Completion::success(1, 0, 0, true));
        cq.push_completion(Completion::success(2, 0, 0, true));
        assert_eq!(cq.pop().unwrap().cid, 1);
        assert_eq!(cq.pop().unwrap().cid, 2);
        assert!(cq.pop().is_none());
        // Fill the ring once more; the second lap carries phase 0.
        for cid in 3..=6 {
            cq.push_completion(Completion::success(cid, 0, 0, false));
        }
        // The 5th push wrapped the write pointer; phase flipped.
        assert_eq!(cq.pop().unwrap().cid, 3);
        assert_eq!(cq.pop().unwrap().cid, 4);
        assert_eq!(cq.pop().unwrap().cid, 5);
        assert_eq!(cq.pop().unwrap().cid, 6);
        assert!(cq.pop().is_none());
    }

    #[test]
    fn queue_pair_submit_and_poll() {
        let mut pair = QueuePair::new(1, 4);
        let mut entry = [0u8; 64];
        entry[0] = 0x02; // Read
        entry[2] = 9; // cid 9 (bytes 2..4 of DW0)
        let tail = pair.submit(entry).unwrap();
        assert_eq!(tail, 1);
        assert!(pair.poll().is_none());
        pair.cq.push_completion(Completion::success(9, 1, 1, true));
        let (c, head) = pair.poll().unwrap();
        assert_eq!(c.cid, 9);
        assert!(c.is_success());
        assert_eq!(head, 1);
    }
}
