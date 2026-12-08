//! `rustos-syscall` — the RustOS syscall ABI.
//!
//! The single source of truth for the syscall interface, shared by
//! the kernel (`rustos-kernel/src/syscall.rs`, which dispatches on
//! these numbers), userspace (`rustos-libc`, which traps on them),
//! and the process model (`rustos-process/src/syscall.rs`, which
//! re-exports them). Before Batch 12 the numbers lived in two
//! places — `rustos-process` and `rustos-libc` — verified identical
//! by hand; a drift would silently break every userspace program.
//! Now there is one definition, and the other crates re-export it.
//!
//! ## Numbers
//!
//! The low numbers are Linux's (`read` 0, `write` 1, `open` 2,
//! `close` 3, `yield` 24, `getpid` 39, `spawn` 57 — the `fork`
//! slot, RustOS has no `fork` yet — `exit` 60, `wait` 61).
//! RustOS-private syscalls live at 1000 and up: `uptime` 1000
//! (Batch 9), the IPC calls 1001–1003 (Batch 12), `ping` 1004
//! (Phase 7), `input_poll` 1005 (Desktop Phase 1), and the
//! compositor calls 1006–1010 (Desktop Phase 2): `fb_takeover`
//! 1006, `fb_blit` 1007, `surface_submit` 1008,
//! `surface_destroy` 1009, `surface_read` 1010.
//!
//! ## The dispatch table
//!
//! The kernel dispatches through a static table, not a `match`:
//! one row per syscall — `(number, name, handler)` — sorted by
//! number, looked up with [`lookup`] (binary search). A new
//! syscall slots in by adding one row and one handler function;
//! the table shape, the lookup, and the sortedness pin live here
//! so the kernel cannot drift from them. [`SyscallHandler`] is
//! generic over the devices type so the kernel's table can use
//! its own `SyscallDevices` trait object while the shape stays
//! in this crate.
//!
//! ## Errors
//!
//! The kernel returns a *negative* errno in `rax` on error
//! (Linux convention); [`Error`] is not defined here —
//! `rustos-libc` owns the typed error — but the raw negative
//! values are, so the kernel and the tests agree on them.
//!
//! ## Register convention
//!
//! `rax` = number, `rdi` = a0, `rsi` = a1, `rdx` = a2, result in
//! `rax`. Both entry paths (`int 0x80` and the `syscall`
//! instruction) use it, and both call the same dispatcher, so a
//! program behaves identically whichever trap it issues.

#![cfg_attr(not(test), no_std)]

/// read(fd, buf, len) -> bytes read, or negative errno.
pub const SYS_READ: u64 = 0;
/// write(fd, buf, len) -> bytes written, or negative errno.
pub const SYS_WRITE: u64 = 1;
/// open(path, flags) -> fd, or negative errno.
pub const SYS_OPEN: u64 = 2;
/// close(fd) -> 0, or negative errno.
pub const SYS_CLOSE: u64 = 3;
/// yield() -> 0. Voluntarily give up the CPU.
pub const SYS_YIELD: u64 = 24;
/// getpid() -> pid.
pub const SYS_GETPID: u64 = 39;
/// spawn(path, ...) -> new pid, or negative errno.
pub const SYS_SPAWN: u64 = 57;
/// exit(code) -> never returns.
pub const SYS_EXIT: u64 = 60;
/// wait(pid) -> exit code, or negative errno; blocks if not exited.
pub const SYS_WAIT: u64 = 61;

/// uptime() -> milliseconds since boot. RustOS-private number:
/// the low numbers are Linux's, and Linux has no uptime syscall
/// (`sysinfo` is 99 and returns a struct), so the RustOS-private
/// range starts at 1000 and uptime takes the first slot.
/// Added in Batch 9 for the userspace shell's `uptime` builtin.
pub const SYS_UPTIME: u64 = 1000;

/// msg_send(dst_pid, buf, len) -> bytes sent, or negative errno.
/// Send a message to another task's mailbox (see `rustos-ipc`).
/// RustOS-private, Batch 12.
pub const SYS_MSG_SEND: u64 = 1001;
/// msg_recv(buf, len) -> bytes received, or negative errno.
/// Block until a message arrives in this task's mailbox, then
/// copy it out. RustOS-private, Batch 12.
pub const SYS_MSG_RECV: u64 = 1002;
/// msg_try_recv(buf, len) -> bytes received, or negative errno.
/// Like `msg_recv`, but returns `-EAGAIN` at once when the
/// mailbox is empty instead of blocking. RustOS-private, Batch 12.
pub const SYS_MSG_TRY_RECV: u64 = 1003;
/// ping(target_ip) -> round-trip time in milliseconds, or negative
/// errno. Send one ICMP echo request to `target_ip` (four octets
/// packed big-endian: a.b.c.d -> (a<<24)|(b<<16)|(c<<8)|d) and wait
/// for the echo reply. RustOS-private, Phase 7 (virtio-net):
/// the first network syscall, and the only one until the socket
/// syscalls land — the kernel owns the whole exchange (ARP +
/// ICMP), userspace just asks for the RTT.
pub const SYS_PING: u64 = 1004;
/// input_poll(buf, len) -> 1 when one event was delivered, or
/// negative errno. Non-blocking poll for one queued input event
/// (Desktop Phase 1): copy the oldest queued virtio-input event
/// into `buf` (which must hold at least one [`InputEvent`],
/// [`INPUT_EVENT_LEN`] bytes) and return 1, or `-EAGAIN` when the
/// queue is empty. A buffer shorter than one event is `-EINVAL`,
/// a bad pointer `-EFAULT`. RustOS-private: the input queue is
/// one queue for both keyboards and mice — the event's `kind`
/// tag says which device it came from — so one syscall serves
/// every input device, and a userspace poll loop (`input_poll`,
/// then `yield` on empty) is the whole consumer.
pub const SYS_INPUT_POLL: u64 = 1005;
/// fb_takeover() -> 0, or negative errno. Register the caller as
/// the compositor (Desktop Phase 2): after takeover the kernel
/// stops mirroring console prints to the display (the display
/// keeps the last mirrored frame until the compositor's first
/// blit clears it) and only the registered compositor may call
/// `fb_blit` / `surface_read`. Only one compositor at a time — a
/// second caller gets `-EBUSY`. Re-takeover by the registered
/// compositor is idempotent (success), so an init restart of the
/// compositor re-registers cleanly. RustOS-private.
pub const SYS_FB_TAKEOVER: u64 = 1006;
/// fb_blit(buf, len, packed_rect) -> 0, or negative errno.
/// Copy a Bgr rect (4 bytes/pixel, row-major, caller stride ==
/// `w`) from the caller's buffer into the kernel framebuffer at
/// (`x`, `y`), then flush that rect to the display. Only the
/// registered compositor may call it (`-EPERM` otherwise). A
/// buffer shorter than `w*h*4` is `-EINVAL`, a bad pointer
/// `-EFAULT`, a rect outside the screen is `-EINVAL`, and a rect
/// over [`FB_BLIT_MAX_PIXELS`] pixels is `-EINVAL` (the screen
/// is the cap: 1024x768 is fine, larger is not a thing).
/// `packed_rect` packs the rect into one register (the
/// dispatcher carries three arguments — see [`pack_blit_rect`]).
/// RustOS-private, Desktop Phase 2.
pub const SYS_FB_BLIT: u64 = 1007;
/// surface_submit(id, packed_geom, buf) -> new surface id, or
/// negative errno. Submit pixels into the kernel surface relay
/// pool (Desktop Phase 2): `id == 0` allocates a new surface and
/// returns its id; `id != 0` updates the caller's OWN surface
/// (another task's id is `-EPERM`, an unknown id is `-ESRCH`).
/// `packed_geom` packs (`x`, `y`, `w`, `h`, `z`) into one
/// register (the dispatcher carries three arguments — see
/// [`pack_surface_geom`]); the pixel buffer holds exactly
/// `w*h*4` Bgr bytes (no separate length argument — the length
/// is implicit in the geometry, and the buffer is validated for
/// exactly that many bytes). Oversize geometry (`w` or `h` over
/// [`MAX_SURFACE_W`] / [`MAX_SURFACE_H`]) is `-EFBIG`, a full
/// pool is `-ENOSPC`, a bad pointer is `-EFAULT`. Surfaces are
/// owned by the submitting pid and dropped when that task exits.
/// RustOS-private.
pub const SYS_SURFACE_SUBMIT: u64 = 1008;
/// surface_destroy(id) -> 0, or negative errno. Destroy the
/// caller's own surface (`-ESRCH` unknown id, `-EPERM` not
/// yours). RustOS-private, Desktop Phase 2.
pub const SYS_SURFACE_DESTROY: u64 = 1009;
/// surface_read(id, buf, len) -> bytes copied, or negative
/// errno. For the compositor ONLY (`-EPERM` otherwise): copy one
/// surface's header ([`SurfaceHeader`], [`SURFACE_HEADER_LEN`]
/// bytes) plus its pixels into the caller's buffer. Unknown id
/// is `-ESRCH`; a buffer shorter than the surface's total size
/// is `-EINVAL`. A zero-length call probes: it returns the total
/// bytes the surface needs (header + pixels) without copying.
/// The compositor discovers surfaces by probing ids
/// `1..=MAX_SURFACES` — there is no separate list syscall.
/// RustOS-private, Desktop Phase 2.
pub const SYS_SURFACE_READ: u64 = 1010;
/// focus_set(pid) -> 0, or negative errno. Set the keyboard-focus
/// pid (Desktop Phase 3): after this, keyboard events from
/// `input_poll` go ONLY to `pid` — any other caller gets
/// `-EAGAIN` without consuming the event. `pid == 0` clears the
/// focus (back to the legacy Phase 1 behaviour: any poller gets
/// keyboard events). An unknown (or dead) pid is `-ESRCH`. Mouse
/// events are not affected by focus: they go to the
/// framebuffer-takeover pid (the compositor) once one exists, else
/// any poller. The focus also clears itself lazily when the
/// focused task exits (a poll that finds the focused pid dead
/// treats focus as unset), so a dead terminal can never wedge the
/// keyboard. RustOS-private.
pub const SYS_FOCUS_SET: u64 = 1011;
/// task_list(buf, len) -> count, or negative errno. Fill `buf`
/// with [`TaskInfo`] entries (one per live userspace task, in pid
/// order, up to `len / TASK_INFO_LEN` entries) and return how many
/// were written. A buffer that holds no whole entry returns 0 —
/// never an error for a short buffer. Kernel tasks (idle, workers)
/// are not listed: this is the app list (what the compositor's
/// panel shows), not a kernel debugger. RustOS-private, Desktop
/// Phase 3.
pub const SYS_TASK_LIST: u64 = 1012;

/// Most surfaces the kernel relay pool holds at once (Desktop
/// Phase 2). A full pool answers `-ENOSPC` on `surface_submit`.
pub const MAX_SURFACES: usize = 8;
/// Widest a relay surface may be, in pixels (Desktop Phase 2).
/// Wider is `-EFBIG` on `surface_submit`.
pub const MAX_SURFACE_W: u32 = 256;
/// Tallest a relay surface may be, in pixels (Desktop Phase 2).
/// Taller is `-EFBIG` on `surface_submit`.
pub const MAX_SURFACE_H: u32 = 256;
/// Most pixels one `fb_blit` may copy: the screen itself,
/// 1024x768 (Desktop Phase 2). Larger is `-EINVAL` — larger is
/// not a thing, the screen is the cap. Note this is 3 MiB of
/// pixels, over the dispatcher's 1 MiB `MAX_SYSCALL_LEN`: the
/// blit handler does NOT apply that cap (the geometry cap bounds
/// the copy instead), so a full-screen clear blits in one call.
pub const FB_BLIT_MAX_PIXELS: u64 = 1024 * 768;
/// The display geometry `fb_blit` and the compositor assume:
/// the virtio-gpu fallback (1024x768) — what QEMU `virt` reports.
/// A blit outside the real geometry is `-EINVAL` from the kernel.
pub const DISPLAY_WIDTH: u32 = 1024;
/// The display geometry `fb_blit` and the compositor assume (see
/// [`DISPLAY_WIDTH`]).
pub const DISPLAY_HEIGHT: u32 = 768;

/// Pack a blit rect into one syscall register (Desktop Phase 2):
/// `x` in bits 0..12, `y` in 12..24, `w` in 24..36, `h` in
/// 36..48 — 12 bits each, so coordinates up to 4095, past the
/// 1024x768 screen with room. The dispatcher carries three
/// register arguments, and `fb_blit` needs six values (`buf`,
/// `len`, `x`, `y`, `w`, `h`), so the rect travels packed; the
/// kernel unpacks it with [`unpack_blit_rect`] before any
/// validation. Values over 4095 are truncated on pack — callers
/// pass screen coordinates, never larger.
pub const fn pack_blit_rect(x: u32, y: u32, w: u32, h: u32) -> u64 {
    ((x & 0xFFF) as u64)
        | (((y & 0xFFF) as u64) << 12)
        | (((w & 0xFFF) as u64) << 24)
        | (((h & 0xFFF) as u64) << 36)
}

/// Unpack a [`pack_blit_rect`] value: (`x`, `y`, `w`, `h`).
pub const fn unpack_blit_rect(packed: u64) -> (u32, u32, u32, u32) {
    (
        (packed & 0xFFF) as u32,
        ((packed >> 12) & 0xFFF) as u32,
        ((packed >> 24) & 0xFFF) as u32,
        ((packed >> 36) & 0xFFF) as u32,
    )
}

/// Pack surface geometry into one syscall register (Desktop
/// Phase 2): `x` in bits 0..12, `y` in 12..24, `w` in 24..36,
/// `h` in 36..48, `z` in 48..56 — the same 12-bit fields as the
/// blit rect, plus an 8-bit z-order (0 bottom, 255 top). The
/// dispatcher carries three register arguments, and
/// `surface_submit` needs eight values (`id`, `x`, `y`, `w`,
/// `h`, `z`, `buf`, `len` — and `len` is implicit in `w*h*4`,
/// so seven travel), so the geometry travels packed; the kernel
/// unpacks it with [`unpack_surface_geom`] before any
/// validation. Values over their field width are truncated on
/// pack — callers pass in-range geometry, never larger.
pub const fn pack_surface_geom(x: u32, y: u32, w: u32, h: u32, z: u32) -> u64 {
    ((x & 0xFFF) as u64)
        | (((y & 0xFFF) as u64) << 12)
        | (((w & 0xFFF) as u64) << 24)
        | (((h & 0xFFF) as u64) << 36)
        | (((z & 0xFF) as u64) << 48)
}

/// Unpack a [`pack_surface_geom`] value: (`x`, `y`, `w`, `h`, `z`).
pub const fn unpack_surface_geom(packed: u64) -> (u32, u32, u32, u32, u32) {
    (
        (packed & 0xFFF) as u32,
        ((packed >> 12) & 0xFFF) as u32,
        ((packed >> 24) & 0xFFF) as u32,
        ((packed >> 36) & 0xFFF) as u32,
        ((packed >> 48) & 0xFF) as u32,
    )
}

/// One surface's header on the `surface_read` ABI: eight `u32`s
/// little-endian — `id`, `x`, `y`, `w`, `h`, `z`, `pixel_len`
/// (the pixel bytes that follow the header, `w*h*4`), `owner`
/// (the submitting task's pid — Desktop Phase 3, so the
/// compositor can click-to-focus: a click on a surface focuses
/// its owner) — then the pixels, Bgr like the framebuffer.
/// `#[repr(C)]`, 32 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SurfaceHeader {
    /// The surface's id (as allocated by `surface_submit`).
    pub id: u32,
    /// Screen x of the surface's top-left corner.
    pub x: u32,
    /// Screen y of the surface's top-left corner.
    pub y: u32,
    /// Surface width in pixels.
    pub w: u32,
    /// Surface height in pixels.
    pub h: u32,
    /// Z-order (0 bottom, 255 top): later surfaces draw over
    /// earlier ones in the compositor's z-sorted pass.
    pub z: u32,
    /// Pixel bytes following this header: `w*h*4`.
    pub pixel_len: u32,
    /// The submitting task's pid (Desktop Phase 3): the owner
    /// a click on this surface focuses. 0 means "no owner"
    /// (only a default-constructed header ever says that).
    pub owner: u32,
}

/// One [`SurfaceHeader`] on the wire, in bytes.
pub const SURFACE_HEADER_LEN: usize = 32;

/// Total bytes `surface_read` needs for a `w`x`h` surface:
/// the header plus `w*h*4` pixel bytes — the size a zero-length
/// probe returns, and the minimum buffer for a real read.
pub const fn surface_read_size(w: u32, h: u32) -> usize {
    SURFACE_HEADER_LEN + (w as usize) * (h as usize) * 4
}

impl SurfaceHeader {
    /// Build a header from its fields (`pixel_len` is derived:
    /// `w*h*4`). `owner` is the submitting task's pid (Desktop
    /// Phase 3 — the compositor's click-to-focus target).
    pub const fn new(id: u32, x: u32, y: u32, w: u32, h: u32, z: u32, owner: u32) -> Self {
        Self {
            id,
            x,
            y,
            w,
            h,
            z,
            pixel_len: w * h * 4,
            owner,
        }
    }

    /// Decode a header from its 32 little-endian bytes.
    pub fn from_bytes(bytes: &[u8; SURFACE_HEADER_LEN]) -> Self {
        Self {
            id: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            x: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            y: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            w: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            h: u32::from_le_bytes(bytes[16..20].try_into().unwrap()),
            z: u32::from_le_bytes(bytes[20..24].try_into().unwrap()),
            pixel_len: u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            owner: u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
        }
    }

    /// Encode a header into its 32 little-endian bytes.
    pub fn to_bytes(self) -> [u8; SURFACE_HEADER_LEN] {
        let mut out = [0u8; SURFACE_HEADER_LEN];
        out[0..4].copy_from_slice(&self.id.to_le_bytes());
        out[4..8].copy_from_slice(&self.x.to_le_bytes());
        out[8..12].copy_from_slice(&self.y.to_le_bytes());
        out[12..16].copy_from_slice(&self.w.to_le_bytes());
        out[16..20].copy_from_slice(&self.h.to_le_bytes());
        out[20..24].copy_from_slice(&self.z.to_le_bytes());
        out[24..28].copy_from_slice(&self.pixel_len.to_le_bytes());
        out[28..32].copy_from_slice(&self.owner.to_le_bytes());
        out
    }
}

/// One live userspace task on the `task_list` ABI (Desktop
/// Phase 3): a pid plus a name. `#[repr(C)]`, 24 bytes: `pid`
/// (`u64`), then `name` — 16 bytes, NUL-padded, truncated at 16
/// (program names are short: "compositor" is 10). The name is
/// NOT guaranteed NUL-terminated when it fills all 16 bytes —
/// read it with [`TaskInfo::name_str`], which stops at the first
/// NUL (or the end).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TaskInfo {
    /// The task's pid.
    pub pid: u64,
    /// The task's name (see the struct docs).
    pub name: [u8; TASK_NAME_LEN],
}

/// One [`TaskInfo`] on the wire, in bytes.
pub const TASK_INFO_LEN: usize = 24;
/// Bytes in a [`TaskInfo`] name.
pub const TASK_NAME_LEN: usize = 16;

impl TaskInfo {
    /// Build from a pid and an already-sized name (NUL-padded by
    /// the caller when shorter).
    pub const fn new(pid: u64, name: [u8; TASK_NAME_LEN]) -> Self {
        Self { pid, name }
    }

    /// Build from a pid and a name string: the name is copied,
    /// truncated to [`TASK_NAME_LEN`] bytes, and NUL-padded.
    /// A name that fills all 16 bytes has no trailing NUL (see
    /// the struct docs).
    pub fn from_pid_name(pid: u64, name: &str) -> Self {
        let mut bytes = [0u8; TASK_NAME_LEN];
        let src = name.as_bytes();
        let n = src.len().min(TASK_NAME_LEN);
        bytes[..n].copy_from_slice(&src[..n]);
        Self { pid, name: bytes }
    }

    /// The name as a string: up to the first NUL (or the end of
    /// the field). Non-UTF-8 bytes (never produced by the kernel,
    /// whose names are program names) read as the empty string.
    pub fn name_str(&self) -> &str {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(TASK_NAME_LEN);
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }

    /// Decode one entry from its 24 little-endian bytes.
    pub fn from_bytes(bytes: &[u8; TASK_INFO_LEN]) -> Self {
        Self {
            pid: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            name: bytes[8..24].try_into().unwrap(),
        }
    }

    /// Encode one entry into its 24 little-endian bytes.
    pub fn to_bytes(self) -> [u8; TASK_INFO_LEN] {
        let mut out = [0u8; TASK_INFO_LEN];
        out[0..8].copy_from_slice(&self.pid.to_le_bytes());
        out[8..24].copy_from_slice(&self.name);
        out
    }
}

/// The kind tag of an [`InputEvent`]: which device the event came
/// from. The values are the ABI — a keyboard, a mouse, or a device
/// the driver could not classify (a tablet reports absolute axes
/// only, so it lands here).
pub const INPUT_KIND_UNKNOWN: u16 = 0;
/// The kind tag of an [`InputEvent`] from a keyboard.
pub const INPUT_KIND_KEYBOARD: u16 = 1;
/// The kind tag of an [`InputEvent`] from a mouse (or other pointer).
pub const INPUT_KIND_MOUSE: u16 = 2;

/// One input event on the `input_poll` ABI: the evdev
/// type/code/value triple ([`VirtioInputEvent`]'s wire shape in
/// `rustos-storage`), plus the `kind` tag naming the device it
/// came from, so one queue serves keyboards and mice and
/// userspace can tell them apart. `#[repr(C)]`, 12 bytes: three
/// `u16`s, then `value` at offset 8 (two padding bytes after
/// `code` — the `i32` needs 4-byte alignment).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputEvent {
    /// Which device this event came from (`INPUT_KIND_*`).
    pub kind: u16,
    /// The evdev event type (`EV_KEY` 1, `EV_REL` 2, `EV_ABS` 3,
    /// `EV_SYN` 0, …).
    pub ev_type: u16,
    /// The evdev event code (a key/button code, or a relative /
    /// absolute axis number).
    pub code: u16,
    /// The evdev event value (key press 1 / release 0, a relative
    /// delta, or an absolute axis position).
    pub value: i32,
}

/// One [`InputEvent`] on the wire, in bytes.
pub const INPUT_EVENT_LEN: usize = 12;

impl InputEvent {
    /// Build an event from its fields.
    pub const fn new(kind: u16, ev_type: u16, code: u16, value: i32) -> Self {
        Self {
            kind,
            ev_type,
            code,
            value,
        }
    }

    /// Decode one event from its 12 little-endian bytes.
    pub fn from_bytes(bytes: &[u8; INPUT_EVENT_LEN]) -> Self {
        Self {
            kind: u16::from_le_bytes([bytes[0], bytes[1]]),
            ev_type: u16::from_le_bytes([bytes[2], bytes[3]]),
            code: u16::from_le_bytes([bytes[4], bytes[5]]),
            value: i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        }
    }

    /// Encode one event into its 12 little-endian bytes.
    pub fn to_bytes(self) -> [u8; INPUT_EVENT_LEN] {
        let mut out = [0u8; INPUT_EVENT_LEN];
        out[0..2].copy_from_slice(&self.kind.to_le_bytes());
        out[2..4].copy_from_slice(&self.ev_type.to_le_bytes());
        out[4..6].copy_from_slice(&self.code.to_le_bytes());
        out[8..12].copy_from_slice(&self.value.to_le_bytes());
        out
    }
}

/// Standard file descriptors.
pub const FD_STDIN: u64 = 0;
/// Standard file descriptors.
pub const FD_STDOUT: u64 = 1;
/// Standard file descriptors.
pub const FD_STDERR: u64 = 2;

/// `open` flags (Linux-compatible values): read-only access.
pub const O_RDONLY: u32 = 0;
/// `open` flags (Linux-compatible values): write-only access.
pub const O_WRONLY: u32 = 1;
/// `open` flags (Linux-compatible values): read/write access.
pub const O_RDWR: u32 = 2;
/// `open` flags (Linux-compatible value, `0o200000`): the path must
/// be a directory — `open` with this flag on a file is `-ENOTDIR`,
/// and `open` without it on a directory is `-EISDIR`. Added in
/// Batch 14 for `ls`: a directory open is how the shell lists.
pub const O_DIRECTORY: u32 = 0o200000;
/// `open` flags (Linux-compatible value, `0o100`): create the file
/// if it does not exist. Added in Batch 15 for the shell's `write`
/// builtin: the disk fs is writable, so `open` can create.
/// (Lived in `rustos-libc/src/io.rs` before Batch 15; the single
/// source of truth is here, and libc re-exports it.)
pub const O_CREAT: u32 = 0o100;
/// `open` flags (Linux-compatible value, `0o1000`): truncate the
/// file to zero length. Added in Batch 15, same move as `O_CREAT`.
pub const O_TRUNC: u32 = 0o1000;
/// `open` flags (Linux-compatible value, `0o2000`): all writes
/// append at the end. Added in Batch 15, same move as `O_CREAT`.
pub const O_APPEND: u32 = 0o2000;

/// EPERM: operation not permitted (a non-compositor calling
/// `fb_blit` / `surface_read`, or a task touching another task's
/// surface). Added in Desktop Phase 2: the first permission
/// check in the syscall ABI.
pub const ERR_PERM: i64 = -1;
/// ENOENT: no such file or directory (an `open` of an unknown
/// path, or any file call with no ramdisk installed). Added in
/// Batch 14: `open` is the first syscall that can name a file.
pub const ERR_NOENT: i64 = -2;
/// EIO: I/O error (an AHCI transfer failed, or a disk flush
/// failed). Added in Batch 15: the first syscall path that can
/// fail in hardware, not just in the arguments.
pub const ERR_IO: i64 = -5;
/// ENOSPC: no space left on device (the disk rustfs partition is
/// full, or a directory is full). Added in Batch 15: the first
/// writable fs, so the first time "no space" is a real answer.
pub const ERR_NOSPC: i64 = -28;
/// EFBIG: file too large (a `write` that would push a file past
/// rustfs's 48 KiB cap). Added in Batch 15: the first write path,
/// so the first time a file can be too big for its format.
pub const ERR_FBIG: i64 = -27;
/// ESRCH: no such process (a `msg_send` to an unknown or dead pid).
pub const ERR_SRCH: i64 = -3;
/// EBADF: bad file descriptor.
pub const ERR_BADF: i64 = -9;
/// EAGAIN: try again (would block — empty mailbox, full mailbox).
pub const ERR_AGAIN: i64 = -11;
/// ENOMEM: out of memory (a `spawn` whose program could not be
/// mapped, or whose frame allocation failed). Added in Batch 13:
/// `spawn` is the first syscall that can run the machine out of
/// memory, so it is the first that needs the number.
pub const ERR_NOMEM: i64 = -12;
/// EFAULT: bad address (null or unmapped buffer).
pub const ERR_FAULT: i64 = -14;
/// ENOTDIR: not a directory (an `open` with `O_DIRECTORY` on a
/// file). Added in Batch 14.
pub const ERR_NOTDIR: i64 = -20;
/// EISDIR: is a directory (an `open` without `O_DIRECTORY` on a
/// directory, or a `cat` of one). Added in Batch 14.
pub const ERR_ISDIR: i64 = -21;
/// EINVAL: invalid argument (oversize buffer, message too long,
/// receive buffer smaller than the queued message).
pub const ERR_INVAL: i64 = -22;
/// EBUSY: device or resource busy (a second task calling
/// `fb_takeover` while a compositor is registered). Added in
/// Desktop Phase 2: the first single-owner resource in the ABI.
pub const ERR_BUSY: i64 = -16;
/// EMFILE: too many open files (the calling task's fd table is
/// full — 16 entries, Batch 14). Added in Batch 14.
pub const ERR_MFILE: i64 = -24;
/// ENOSYS: unknown syscall, or a defined syscall the kernel does
/// not implement yet (never fake success).
pub const ERR_NOSYS: i64 = -38;
/// ETIMEDOUT: timed out (a `ping` whose echo reply never came
/// back). Added in Phase 7: the first syscall with a network
/// timeout, so the first that needs the number.
pub const ERR_TIMEDOUT: i64 = -110;
/// EHOSTUNREACH: no route to host (a `ping` whose ARP request
/// never got a reply — the target's MAC is unknown). Added in
/// Phase 7, same reason as `ERR_TIMEDOUT`.
pub const ERR_HOSTUNREACH: i64 = -113;

/// Human-readable name for a syscall number, or "unknown".
pub fn syscall_name(n: u64) -> &'static str {
    match n {
        SYS_READ => "read",
        SYS_WRITE => "write",
        SYS_OPEN => "open",
        SYS_CLOSE => "close",
        SYS_YIELD => "yield",
        SYS_GETPID => "getpid",
        SYS_SPAWN => "spawn",
        SYS_EXIT => "exit",
        SYS_WAIT => "wait",
        SYS_UPTIME => "uptime",
        SYS_MSG_SEND => "msg_send",
        SYS_MSG_RECV => "msg_recv",
        SYS_MSG_TRY_RECV => "msg_try_recv",
        SYS_PING => "ping",
        SYS_INPUT_POLL => "input_poll",
        SYS_FB_TAKEOVER => "fb_takeover",
        SYS_FB_BLIT => "fb_blit",
        SYS_SURFACE_SUBMIT => "surface_submit",
        SYS_SURFACE_DESTROY => "surface_destroy",
        SYS_SURFACE_READ => "surface_read",
        SYS_FOCUS_SET => "focus_set",
        SYS_TASK_LIST => "task_list",
        _ => "unknown",
    }
}

/// All defined syscalls, in number order.
pub const ALL_SYSCALLS: &[(u64, &str)] = &[
    (SYS_READ, "read"),
    (SYS_WRITE, "write"),
    (SYS_OPEN, "open"),
    (SYS_CLOSE, "close"),
    (SYS_YIELD, "yield"),
    (SYS_GETPID, "getpid"),
    (SYS_SPAWN, "spawn"),
    (SYS_EXIT, "exit"),
    (SYS_WAIT, "wait"),
    (SYS_UPTIME, "uptime"),
    (SYS_MSG_SEND, "msg_send"),
    (SYS_MSG_RECV, "msg_recv"),
    (SYS_MSG_TRY_RECV, "msg_try_recv"),
    (SYS_PING, "ping"),
    (SYS_INPUT_POLL, "input_poll"),
    (SYS_FB_TAKEOVER, "fb_takeover"),
    (SYS_FB_BLIT, "fb_blit"),
    (SYS_SURFACE_SUBMIT, "surface_submit"),
    (SYS_SURFACE_DESTROY, "surface_destroy"),
    (SYS_SURFACE_READ, "surface_read"),
    (SYS_FOCUS_SET, "focus_set"),
    (SYS_TASK_LIST, "task_list"),
];

/// What a syscall did. `Returned` carries the value that goes in
/// the caller's `rax`; `Exited` means the calling task is finished
/// and must never be returned to; `Blocked` means the caller must
/// sleep until the waited-on event happens (the model dispatch in
/// `rustos-process` returns it for `wait` on a live child; the
/// real kernel blocks inside the handler instead — see
/// `rustos-kernel/src/syscall.rs` — and never surfaces it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyscallOutcome {
    Returned(i64),
    Exited(i32),
    Blocked,
}

/// One handler in the dispatch table: the syscall's register
/// arguments (`a0`, `a1`, `a2`) plus the devices it acts through.
/// Generic over the devices type `D` so the kernel's table can
/// use its own `SyscallDevices` trait object while the table
/// shape lives here.
pub type SyscallHandler<D> = fn(u64, u64, u64, &mut D) -> SyscallOutcome;

/// Look a syscall number up in a dispatch table: a static slice
/// of `(number, name, handler)` rows, sorted by number. Binary
/// search — O(log n) over a table that will only grow as the ABI
/// does. Returns the handler, or `None` for an unknown number
/// (the dispatcher answers `-ENOSYS`). The table must be sorted;
/// the kernel's tests pin that for its own table.
///
/// Generic over the handler type `H` (it only needs to be
/// `Copy`): the kernel's table holds higher-ranked handlers over
/// a `dyn SyscallDevices` trait object, while the process model
/// and this crate's own test hold plain `SyscallHandler<D>` fns —
/// one lookup serves both shapes.
pub fn lookup<H: Copy>(table: &[(u64, &'static str, H)], number: u64) -> Option<H> {
    table
        .binary_search_by_key(&number, |(n, _, _)| *n)
        .ok()
        .map(|i| table[i].2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn returns_42(_a0: u64, _a1: u64, _a2: u64, _d: &mut ()) -> SyscallOutcome {
        SyscallOutcome::Returned(42)
    }

    #[test]
    fn numbers_are_pinned() {
        // The values the kernel, libc, and the process model all
        // agree on. If any of these change, every userspace program
        // breaks silently — pin them here, at the single source of
        // truth.
        assert_eq!(SYS_READ, 0);
        assert_eq!(SYS_WRITE, 1);
        assert_eq!(SYS_OPEN, 2);
        assert_eq!(SYS_CLOSE, 3);
        assert_eq!(SYS_YIELD, 24);
        assert_eq!(SYS_GETPID, 39);
        assert_eq!(SYS_SPAWN, 57);
        assert_eq!(SYS_EXIT, 60);
        assert_eq!(SYS_WAIT, 61);
        // RustOS-private range: uptime first (1000), then IPC.
        assert_eq!(SYS_UPTIME, 1000);
        assert_eq!(SYS_MSG_SEND, 1001);
        assert_eq!(SYS_MSG_RECV, 1002);
        assert_eq!(SYS_MSG_TRY_RECV, 1003);
        assert_eq!(SYS_PING, 1004);
        assert_eq!(SYS_INPUT_POLL, 1005);
        assert_eq!(SYS_FB_TAKEOVER, 1006);
        assert_eq!(SYS_FB_BLIT, 1007);
        assert_eq!(SYS_SURFACE_SUBMIT, 1008);
        assert_eq!(SYS_SURFACE_DESTROY, 1009);
        assert_eq!(SYS_SURFACE_READ, 1010);
        // Desktop Phase 3: focus + task list take the next two
        // slots.
        assert_eq!(SYS_FOCUS_SET, 1011);
        assert_eq!(SYS_TASK_LIST, 1012);
        assert_eq!(MAX_SURFACES, 8);
        assert_eq!(MAX_SURFACE_W, 256);
        assert_eq!(MAX_SURFACE_H, 256);
        assert_eq!(FB_BLIT_MAX_PIXELS, 1024 * 768);
        assert_eq!(DISPLAY_WIDTH, 1024);
        assert_eq!(DISPLAY_HEIGHT, 768);
        assert_eq!(SURFACE_HEADER_LEN, 32);
        assert_eq!(core::mem::size_of::<SurfaceHeader>(), SURFACE_HEADER_LEN);
        assert_eq!(surface_read_size(256, 256), 32 + 256 * 256 * 4);
        assert_eq!(surface_read_size(0, 0), SURFACE_HEADER_LEN);
        // Desktop Phase 3: one task-list entry is pid + 16 name
        // bytes, 24 in all.
        assert_eq!(TASK_INFO_LEN, 24);
        assert_eq!(TASK_NAME_LEN, 16);
        assert_eq!(core::mem::size_of::<TaskInfo>(), TASK_INFO_LEN);
        assert_eq!(INPUT_KIND_UNKNOWN, 0);
        assert_eq!(INPUT_KIND_KEYBOARD, 1);
        assert_eq!(INPUT_KIND_MOUSE, 2);
        assert_eq!(INPUT_EVENT_LEN, 12);
        assert_eq!(core::mem::size_of::<InputEvent>(), INPUT_EVENT_LEN);
        assert_eq!(FD_STDIN, 0);
        assert_eq!(FD_STDOUT, 1);
        assert_eq!(FD_STDERR, 2);
        // `open` flags are the Linux values (Batch 14, Batch 15).
        assert_eq!(O_RDONLY, 0);
        assert_eq!(O_WRONLY, 1);
        assert_eq!(O_RDWR, 2);
        assert_eq!(O_DIRECTORY, 0o200000);
        assert_eq!(O_CREAT, 0o100);
        assert_eq!(O_TRUNC, 0o1000);
        assert_eq!(O_APPEND, 0o2000);
        // Errnos are the negative values the kernel returns.
        assert_eq!(ERR_IO, -5);
        assert_eq!(ERR_NOENT, -2);
        assert_eq!(ERR_NOSPC, -28);
        assert_eq!(ERR_FBIG, -27);
        assert_eq!(ERR_SRCH, -3);
        assert_eq!(ERR_BADF, -9);
        assert_eq!(ERR_AGAIN, -11);
        assert_eq!(ERR_FAULT, -14);
        assert_eq!(ERR_NOTDIR, -20);
        assert_eq!(ERR_ISDIR, -21);
        assert_eq!(ERR_INVAL, -22);
        assert_eq!(ERR_MFILE, -24);
        assert_eq!(ERR_NOSYS, -38);
        assert_eq!(ERR_TIMEDOUT, -110);
        assert_eq!(ERR_HOSTUNREACH, -113);
        assert_eq!(ERR_PERM, -1);
        assert_eq!(ERR_BUSY, -16);
    }

    #[test]
    fn names_and_table_agree_and_are_sorted() {
        assert_eq!(ALL_SYSCALLS.len(), 22);
        let mut prev = 0u64;
        for (i, (n, name)) in ALL_SYSCALLS.iter().enumerate() {
            assert_eq!(syscall_name(*n), *name);
            if i > 0 {
                assert!(*n > prev);
            }
            prev = *n;
        }
        assert_eq!(syscall_name(999), "unknown");
        assert_eq!(syscall_name(1013), "unknown");
        assert_eq!(syscall_name(SYS_PING), "ping");
        assert_eq!(syscall_name(SYS_INPUT_POLL), "input_poll");
        assert_eq!(syscall_name(SYS_FB_TAKEOVER), "fb_takeover");
        assert_eq!(syscall_name(SYS_FB_BLIT), "fb_blit");
        assert_eq!(syscall_name(SYS_SURFACE_SUBMIT), "surface_submit");
        assert_eq!(syscall_name(SYS_SURFACE_DESTROY), "surface_destroy");
        assert_eq!(syscall_name(SYS_SURFACE_READ), "surface_read");
        assert_eq!(syscall_name(SYS_FOCUS_SET), "focus_set");
        assert_eq!(syscall_name(SYS_TASK_LIST), "task_list");
    }

    #[test]
    fn blit_rect_packing_round_trips() {
        // The ABI shape: x/y/w/h in 12-bit fields, in order.
        let packed = pack_blit_rect(100, 200, 1024, 768);
        assert_eq!(unpack_blit_rect(packed), (100, 200, 1024, 768));
        assert_eq!(unpack_blit_rect(0), (0, 0, 0, 0));
        // Full screen packs exactly.
        assert_eq!(
            unpack_blit_rect(pack_blit_rect(0, 0, 1024, 768)),
            (0, 0, 1024, 768)
        );
        // Field boundaries do not bleed into each other.
        let packed = pack_blit_rect(0xFFF, 0xFFF, 0xFFF, 0xFFF);
        assert_eq!(unpack_blit_rect(packed), (0xFFF, 0xFFF, 0xFFF, 0xFFF));
        // The fields sit where the doc says (hand-computed).
        assert_eq!(pack_blit_rect(1, 2, 3, 4), 1 | (2 << 12) | (3 << 24) | (4 << 36));
    }

    #[test]
    fn surface_geom_packing_round_trips() {
        // The ABI shape: x/y/w/h in 12-bit fields, z in 8 bits.
        let packed = pack_surface_geom(100, 100, 200, 150, 7);
        assert_eq!(unpack_surface_geom(packed), (100, 100, 200, 150, 7));
        assert_eq!(unpack_surface_geom(0), (0, 0, 0, 0, 0));
        // Max surface geometry packs exactly.
        assert_eq!(
            unpack_surface_geom(pack_surface_geom(768, 512, 256, 256, 255)),
            (768, 512, 256, 256, 255)
        );
        // z is 8 bits: 255 is the top, and the field does not
        // bleed into the h field above it.
        assert_eq!(pack_surface_geom(0, 0, 0, 0, 255), 255u64 << 48);
        assert_eq!(pack_surface_geom(1, 2, 3, 4, 5), 1 | (2 << 12) | (3 << 24) | (4 << 36) | (5 << 48));
    }

    #[test]
    fn surface_header_bytes_round_trip() {
        // The ABI shape: id/x/y/w/h/z/pixel_len/owner,
        // little-endian, 32 bytes, pixel_len derived as w*h*4.
        // The owner (Desktop Phase 3) is the submitting pid — the
        // compositor's click-to-focus target.
        let h = SurfaceHeader::new(3, 100, 100, 200, 150, 7, 5);
        assert_eq!(h.pixel_len, 200 * 150 * 4);
        let bytes = h.to_bytes();
        assert_eq!(bytes.len(), SURFACE_HEADER_LEN);
        assert_eq!(&bytes[0..4], &3u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &100u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &200u32.to_le_bytes());
        assert_eq!(&bytes[20..24], &7u32.to_le_bytes());
        assert_eq!(&bytes[24..28], &(200 * 150 * 4u32).to_le_bytes());
        assert_eq!(&bytes[28..32], &5u32.to_le_bytes());
        assert_eq!(SurfaceHeader::from_bytes(&bytes), h);
        // The default header is all zeros (the empty slot).
        assert_eq!(SurfaceHeader::default(), SurfaceHeader::new(0, 0, 0, 0, 0, 0, 0));
        // The read size is the header plus the pixels.
        assert_eq!(surface_read_size(200, 150), 32 + 200 * 150 * 4);
    }

    #[test]
    fn task_info_bytes_round_trip() {
        // The ABI shape: pid (u64, little-endian) then the name
        // (16 bytes, NUL-padded), 24 bytes in all.
        let t = TaskInfo::from_pid_name(6, "compositor");
        assert_eq!(t.pid, 6);
        assert_eq!(t.name_str(), "compositor");
        let bytes = t.to_bytes();
        assert_eq!(bytes.len(), TASK_INFO_LEN);
        assert_eq!(&bytes[0..8], &6u64.to_le_bytes());
        assert_eq!(&bytes[8..18], b"compositor");
        assert_eq!(&bytes[18..24], &[0u8; 6]);
        assert_eq!(TaskInfo::from_bytes(&bytes), t);
        // A name that fills all 16 bytes has no trailing NUL —
        // `name_str` still reads the whole field.
        let full = TaskInfo::from_pid_name(9, "0123456789abcdef");
        assert_eq!(full.name_str(), "0123456789abcdef");
        assert_eq!(TaskInfo::from_bytes(&full.to_bytes()), full);
        // A longer name truncates at 16 bytes.
        let long = TaskInfo::from_pid_name(9, "0123456789abcdefg");
        assert_eq!(long.name_str(), "0123456789abcdef");
        // The default entry is pid 0 with an empty name.
        assert_eq!(TaskInfo::default().pid, 0);
        assert_eq!(TaskInfo::default().name_str(), "");
    }

    #[test]
    fn input_event_bytes_round_trip() {
        // The ABI shape: kind/type/code/value, little-endian,
        // `value` at offset 8 (two padding bytes after `code`).
        let ev = InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 1);
        let bytes = ev.to_bytes();
        assert_eq!(bytes.len(), INPUT_EVENT_LEN);
        assert_eq!(&bytes[0..2], &1u16.to_le_bytes());
        assert_eq!(&bytes[2..4], &1u16.to_le_bytes());
        assert_eq!(&bytes[4..6], &30u16.to_le_bytes());
        assert_eq!(bytes[6..8], [0, 0], "padding stays zero");
        assert_eq!(&bytes[8..12], &1i32.to_le_bytes());
        assert_eq!(InputEvent::from_bytes(&bytes), ev);
        // A mouse relative move decodes the same way.
        let rel = InputEvent::new(INPUT_KIND_MOUSE, 2, 0, -5);
        assert_eq!(InputEvent::from_bytes(&rel.to_bytes()), rel);
        // The default event is all zeros (the empty ring's slot).
        assert_eq!(InputEvent::default(), InputEvent::new(0, 0, 0, 0));
    }

    #[test]
    fn lookup_finds_handlers_and_misses_unknowns() {
        static TABLE: &[(u64, &str, SyscallHandler<()>)] = &[
            (SYS_READ, "read", returns_42),
            (SYS_WRITE, "write", returns_42),
            (SYS_MSG_SEND, "msg_send", returns_42),
        ];
        assert!(lookup(TABLE, SYS_READ).is_some());
        assert!(lookup(TABLE, SYS_WRITE).is_some());
        assert!(lookup(TABLE, SYS_MSG_SEND).is_some());
        assert!(lookup(TABLE, SYS_EXIT).is_none());
        assert!(lookup(TABLE, 999).is_none());
        // The found handler really runs.
        let h = lookup(TABLE, SYS_READ).unwrap();
        assert_eq!(h(0, 0, 0, &mut ()), SyscallOutcome::Returned(42));
    }
}
