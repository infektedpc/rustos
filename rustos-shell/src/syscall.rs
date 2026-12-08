//! Syscall numbers for the RustOS kernel.
//!
//! Re-exported from `rustos-syscall` (the single source of
//! truth, shared with the kernel, `rustos-libc`, and
//! `rustos-process` — Batch 12). The shell and later userspace
//! programs use them via the `syscall` instruction / `int 0x80`
//! trap the kernel defines. Keep this file a re-export: a second
//! definition here is how a drift silently breaks every
//! userspace program.

/// Syscall numbers, fds, and names — see `rustos-syscall`.
pub use rustos_syscall::{
    syscall_name, ALL_SYSCALLS, FD_STDERR, FD_STDIN, FD_STDOUT, SYS_CLOSE, SYS_EXIT,
    SYS_FB_BLIT, SYS_FB_TAKEOVER, SYS_FOCUS_SET, SYS_GETPID, SYS_INPUT_POLL, SYS_MSG_RECV, SYS_MSG_SEND,
    SYS_MSG_TRY_RECV, SYS_OPEN, SYS_PING, SYS_READ, SYS_SPAWN, SYS_SURFACE_DESTROY,
    SYS_SURFACE_READ, SYS_SURFACE_SUBMIT, SYS_TASK_LIST, SYS_UPTIME, SYS_WAIT, SYS_WRITE, SYS_YIELD,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_distinct_and_named() {
        let nums = [SYS_READ, SYS_WRITE, SYS_OPEN, SYS_CLOSE, SYS_YIELD, SYS_EXIT];
        for (i, a) in nums.iter().enumerate() {
            for b in nums.iter().skip(i + 1) {
                assert_ne!(a, b);
            }
        }
        assert_eq!(syscall_name(SYS_READ), "read");
        assert_eq!(syscall_name(SYS_WRITE), "write");
        assert_eq!(syscall_name(SYS_OPEN), "open");
        assert_eq!(syscall_name(SYS_EXIT), "exit");
        assert_eq!(syscall_name(SYS_YIELD), "yield");
        assert_eq!(syscall_name(SYS_UPTIME), "uptime");
        assert_eq!(SYS_UPTIME, 1000);
        assert_eq!(syscall_name(999), "unknown");
        // Phase 7 (RISC-V port): ping takes the next slot.
        assert_eq!(SYS_PING, 1004);
        assert_eq!(syscall_name(SYS_PING), "ping");
        // Desktop Phase 1: input_poll takes the next slot.
        assert_eq!(SYS_INPUT_POLL, 1005);
        assert_eq!(syscall_name(SYS_INPUT_POLL), "input_poll");
        // Desktop Phase 2: the compositor calls take the next
        // five slots.
        assert_eq!(SYS_FB_TAKEOVER, 1006);
        assert_eq!(syscall_name(SYS_FB_TAKEOVER), "fb_takeover");
        assert_eq!(SYS_FB_BLIT, 1007);
        assert_eq!(syscall_name(SYS_FB_BLIT), "fb_blit");
        assert_eq!(SYS_SURFACE_SUBMIT, 1008);
        assert_eq!(syscall_name(SYS_SURFACE_SUBMIT), "surface_submit");
        assert_eq!(SYS_SURFACE_DESTROY, 1009);
        assert_eq!(syscall_name(SYS_SURFACE_DESTROY), "surface_destroy");
        assert_eq!(SYS_SURFACE_READ, 1010);
        assert_eq!(syscall_name(SYS_SURFACE_READ), "surface_read");
        // Desktop Phase 3: focus + task list take the next two
        // slots.
        assert_eq!(SYS_FOCUS_SET, 1011);
        assert_eq!(syscall_name(SYS_FOCUS_SET), "focus_set");
        assert_eq!(SYS_TASK_LIST, 1012);
        assert_eq!(syscall_name(SYS_TASK_LIST), "task_list");
        assert_eq!(ALL_SYSCALLS.len(), 22);
        assert_eq!(FD_STDOUT, 1);
    }
}
