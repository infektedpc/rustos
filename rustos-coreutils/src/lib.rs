//! `rustos-coreutils` — `ls`, `cat`, `uname`, `clear` (Batch 14),
//! `write` (Batch 15), and `ping` (Phase 7 of the RISC-V port)
//! for the RustOS shell.
//!
//! A `no_std` LIBRARY crate, not standalone programs — and that is
//! deliberate, not a shortcut:
//!
//! * `spawn` ignores `argv` in v1, so a standalone `cat /path`
//!   could never receive its path; and the shell has no
//!   external-command support and no `wait`, so it could never run
//!   one and reap it. Standalone coreutils binaries come when
//!   `argv` lands — until then these are library functions the
//!   shell calls as builtins (see `rustos-sh`).
//! * A library keeps one `RustosAlloc` per program binary: the
//!   shell owns libc's `ALLOCATOR`, and this crate allocates
//!   through it (see `rustos-libc/src/heap.rs`).
//!
//! The commands work over [`rustos_libc::Syscalls`], so host tests
//! drive them through [`rustos_libc::MockBackend`] with no real
//! syscall: `ls` lists a directory fd one line per `read`,
//! `cat` streams a file fd in chunks. Path resolution and
//! normalisation live in the kernel's `open` (see
//! `rustos-kernel/src/fs.rs`); this crate only formats and
//! streams.
//!
//! ## Behaviour
//!
//! * `ls [path]` (default `"/"`): opens the path with
//!   `O_DIRECTORY` and prints the entries sorted, one per line.
//!   `-ENOENT` prints `ls: <path>: No such file or directory`;
//!   `-ENOTDIR` (a file) prints just the file's basename, Unix
//!   style. Directory entries arrive from the kernel one line per
//!   `read` (`"name\n"` / `"name/\n"`); the sort here is what makes
//!   the output deterministic — the kernel yields creation order.
//! * `cat <path>`: streams the file to stdout verbatim (no added
//!   newline — a file without a trailing newline prints without
//!   one, like Unix `cat`). `-ENOENT` and `-EISDIR` print the
//!   matching `cat: <path>: ...` line; no argument prints the
//!   usage line.
//! * `uname`: prints the static `"RustOS 0.1.0 x86_64 rustos"`
//!   (a build-time constant — no syscall).
//! * `clear`: writes `"\x1b[2J\x1b[H"`. The framebuffer console
//!   honours `2J` (erase display, see `rustos-tty`'s
//!   `clear_screen_empties_and_homes`); a serial terminal honours
//!   it too. The VGA text console does not interpret escapes — it
//!   draws them as blocks, a pre-existing VGA limitation, not
//!   something `clear` can work around.
//! * `write <path> <text>` (Batch 15): creates or truncates the
//!   file and writes `<text>` plus a newline. The kernel opens
//!   with `O_WRONLY | O_CREAT | O_TRUNC`; parents are created by
//!   the kernel's `resolve_parent`, so `write /a/b/c.txt ...`
//!   works even when `/a/b` does not exist yet. `-EBADF` means
//!   the disk fs is not mounted (the read-only ramdisk is the
//!   root fs), so the message says so instead of the bare errno;
//!   `-ENOSPC` means the 8 MiB disk partition is full. A short
//!   write (kernel wrote fewer bytes than asked) is an error
//!   line, not silent success.
//! * `rect <x> <y> <w> <h> <color>` (Desktop Phase 2): submit a
//!   solid-colour surface to the compositor through the kernel
//!   relay pool and print its id (`rect: surface 1 (200x150 at
//!   100,100)`). The surface appears on screen. Colours are names
//!   (`red`, `green`, `blue`, `yellow`, `cyan`, `magenta`,
//!   `orange`, `purple`, `white`, `black`, `gray`) or `#rrggbb`
//!   hex. Rects are 1..=256 per side (the pool's cap).
//! * `ping [ip]` (Phase 7): one ICMP echo request to `ip` (a
//!   dotted-quad, default `10.0.2.2` — the QEMU gateway) and
//!   print the round-trip time. Under the default QEMU user
//!   networking only the gateway answers ICMP, so a ping to
//!   anything else reports "host unreachable" (no ARP reply)
//!   or "timed out" (no echo reply) — that is the network, not
//!   the kernel (see `rustos-kernel`'s net module docs). A bad
//!   address prints the usage line.
//! * `input [count]` (Desktop Phase 1): poll `input_poll`
//!   (syscall 1005) and print one line per queued virtio-input
//!   event (see [`format_input_event`]), for at most `count`
//!   events (default 10, clamped to 1..=64) or 2 s by the
//!   `uptime` clock, whichever comes first — then it returns to
//!   the prompt on its own. A dead `uptime` cannot hang it
//!   forever either: [`INPUT_MAX_EMPTY_POLLS`] consecutive empty
//!   polls end the capture too. Unknown event types print as-is;
//!   no input device prints `input: ENOSYS (38)` and returns.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use rustos_libc::{
    uprintln, Error, InputEvent, Syscalls, FD_STDOUT, INPUT_KIND_KEYBOARD, INPUT_KIND_MOUSE,
    MAX_SURFACE_H, MAX_SURFACE_W, O_CREAT, O_DIRECTORY, O_RDONLY, O_TRUNC, O_WRONLY,
};

/// The system version `uname` reports (matches the seed
/// `/README.txt` and the host shell demo's `VERSION`).
pub const VERSION: &str = "RustOS 0.1.0";

/// The whole `uname` line, minus the newline.
pub const UNAME_STRING: &str = "RustOS 0.1.0 x86_64 rustos";

/// `ls [path]`: list a directory, entries sorted, one per line.
/// `path` is `None` for the default (`"/"`).
pub fn ls(sys: &mut Syscalls, path: Option<&str>) {
    let path = path.unwrap_or("/");
    match sys.open(path, O_DIRECTORY) {
        Ok(fd) => {
            let mut names: Vec<String> = Vec::new();
            let mut buf = [0u8; 64];
            loop {
                match sys.read(fd, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let line = core::str::from_utf8(&buf[..n]).unwrap_or("");
                        names.push(line.trim_end_matches('\n').to_string());
                    }
                    Err(_) => break,
                }
            }
            let _ = sys.close(fd);
            names.sort();
            for name in names {
                uprintln!(sys, "{}", name);
            }
        }
        Err(Error::NOENT) => uprintln!(sys, "ls: {}: No such file or directory", path),
        Err(Error::NOTDIR) => uprintln!(sys, "{}", basename(path)),
        Err(e) => uprintln!(sys, "ls: {}: {}", path, e),
    }
}

/// `cat <path>`: stream a file to stdout verbatim. `path` is
/// `None` when the shell got no argument.
pub fn cat(sys: &mut Syscalls, path: Option<&str>) {
    let Some(path) = path else {
        uprintln!(sys, "usage: cat <path>");
        return;
    };
    match sys.open(path, O_RDONLY) {
        Ok(fd) => {
            let mut buf = [0u8; 256];
            loop {
                match sys.read(fd, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let _ = sys.write(FD_STDOUT, &buf[..n]);
                    }
                    Err(_) => break,
                }
            }
            let _ = sys.close(fd);
        }
        Err(Error::NOENT) => uprintln!(sys, "cat: {}: No such file or directory", path),
        Err(Error::ISDIR) => uprintln!(sys, "cat: {}: Is a directory", path),
        Err(e) => uprintln!(sys, "cat: {}: {}", path, e),
    }
}

/// `uname`: print the static system line.
pub fn uname(sys: &mut Syscalls) {
    uprintln!(sys, "{}", UNAME_STRING);
}

/// `write <path> <text>`: create or truncate the file and write
/// `<text>` plus a trailing newline (Batch 15). `path` is `None`
/// when the shell got no argument, `text` is empty when it got
/// no text after the path — both print the usage line.
pub fn write(sys: &mut Syscalls, path: Option<&str>, text: &str) {
    let Some(path) = path else {
        uprintln!(sys, "usage: write <path> <text>");
        return;
    };
    if text.is_empty() {
        uprintln!(sys, "usage: write <path> <text>");
        return;
    }
    match sys.open(path, O_WRONLY | O_CREAT | O_TRUNC) {
        Ok(fd) => {
            let mut data = Vec::with_capacity(text.len() + 1);
            data.extend_from_slice(text.as_bytes());
            data.push(b'\n');
            let result = sys.write(fd, &data);
            let _ = sys.close(fd);
            match result {
                Ok(n) if n == data.len() => {}
                Ok(n) => uprintln!(
                    sys,
                    "write: {}: short write ({} of {} bytes)",
                    path,
                    n,
                    data.len()
                ),
                Err(Error::NOSPC) => {
                    uprintln!(sys, "write: {}: No space left on device", path)
                }
                Err(e) => uprintln!(sys, "write: {}: {}", path, e),
            }
        }
        // Writes only exist on the disk fs: the ramdisk root fs
        // answers -EBADF, and the bare errno would say nothing
        // useful on the shell's line.
        Err(Error::BADF) => uprintln!(
            sys,
            "write: {}: read-only filesystem (disk partition not mounted)",
            path
        ),
        Err(Error::NOSPC) => uprintln!(sys, "write: {}: No space left on device", path),
        Err(e) => uprintln!(sys, "write: {}: {}", path, e),
    }
}

/// `clear`: erase the display and home the cursor.
pub fn clear(sys: &mut Syscalls) {
    let _ = sys.write(FD_STDOUT, b"\x1b[2J\x1b[H");
}

/// Parse a dotted-quad IPv4 address: four decimal octets
/// (0–255), exactly three dots, nothing else. Returns the
/// octets, or `None` for anything else. Pure — host-tested.
/// (The same shape as `rustos-net`'s `Ipv4Addr::parse`, kept
/// here so the shell's builtin does not depend on the net
/// crate — the shell is `no_std` and `rustos-net` is not one
/// of its deps.)
pub fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for slot in out.iter_mut() {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *slot = p.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

/// `ping [ip]` (Phase 7): one ICMP echo request to `ip` (a
/// dotted-quad, default `10.0.2.2` — the QEMU gateway) and
/// print the round-trip time. `target` is `None` when the
/// shell got no argument. Under the default QEMU user
/// networking only the gateway answers ICMP — a ping to
/// anything else reports "host unreachable" (no ARP reply) or
/// "timed out" (no echo reply), and that is the network, not
/// the kernel.
pub fn ping(sys: &mut Syscalls, target: Option<&str>) {
    let target = target.unwrap_or("10.0.2.2");
    let Some(octets) = parse_ipv4(target) else {
        uprintln!(sys, "usage: ping [ip] (e.g. ping 10.0.2.2)");
        return;
    };
    match sys.ping(octets) {
        Ok(ms) => uprintln!(sys, "reply from {}: time={} ms", target, ms),
        Err(Error::NOSYS) => uprintln!(sys, "ping: no network device"),
        Err(Error::HOSTUNREACH) => {
            uprintln!(sys, "ping: {}: host unreachable (no ARP reply)", target)
        }
        Err(Error::TIMEDOUT) => {
            uprintln!(sys, "ping: {}: timed out (no ICMP reply)", target)
        }
        Err(e) => uprintln!(sys, "ping: {}: {}", target, e),
    }
}

/// Events printed per `input` run when the shell got no count.
pub const INPUT_DEFAULT_COUNT: usize = 10;
/// Most events one `input` run ever prints (a larger count
/// argument is clamped to this).
pub const INPUT_MAX_COUNT: usize = 64;
/// The `input` capture window, in milliseconds of `uptime`.
pub const INPUT_TIMEOUT_MS: u64 = 2000;
/// Consecutive empty `input_poll`s that end an `input` capture
/// on their own: the tripwire for a dead `uptime` clock (the
/// deadline above is the real bound on a live system — each
/// empty poll yields, so this many empty polls is far longer
/// than the window on the box).
pub const INPUT_MAX_EMPTY_POLLS: u32 = 10_000;

/// The `kind` tag of an [`InputEvent`] as a word for the
/// diagnostic line: `keyboard`, `mouse`, or `unknown`.
fn input_kind_word(kind: u16) -> &'static str {
    match kind {
        INPUT_KIND_KEYBOARD => "keyboard",
        INPUT_KIND_MOUSE => "mouse",
        _ => "unknown",
    }
}

/// The action word for an `EV_KEY` value: 0 release, 1 press,
/// 2 autorepeat — anything else prints as `value <n>`.
fn key_action_word(value: i32) -> String {
    match value {
        0 => "release".to_string(),
        1 => "press".to_string(),
        2 => "repeat".to_string(),
        v => format!("value {}", v),
    }
}

/// One queued input event as one diagnostic line (pure —
/// host-tested with events built by hand, since the host mock
/// cannot deliver distinct events through `input_poll`):
///
/// * `input: keyboard key 30 press` — an `EV_KEY` key code
///   below `BTN_MISC` (0x100), value 1 press / 0 release /
///   2 autorepeat.
/// * `input: mouse btn 272 press` — an `EV_KEY` code at or
///   above `BTN_MISC`: a mouse (or tablet) button.
/// * `input: mouse rel 0 -5` — an `EV_REL` axis delta.
/// * `input: mouse abs 0 512` — an `EV_ABS` axis position.
/// * `input: syn report` — an `EV_SYN` / `SYN_REPORT` (code 0),
///   the end of one report batch; other `EV_SYN` codes print
///   as `input: syn <code>`.
/// * `input: unknown kind 0 type 17 code 0 value 0` — any other
///   event type (LED, MSC, …) or kind, printed as-is: the
///   kernel passes unrecognized events through, and the
///   diagnostic does the same instead of crashing or hanging.
pub fn format_input_event(ev: &InputEvent) -> String {
    match ev.ev_type {
        // EV_SYN.
        0 => {
            if ev.code == 0 {
                "input: syn report".to_string()
            } else {
                format!("input: syn {}", ev.code)
            }
        }
        // EV_KEY: a key below BTN_MISC, a button at/above it.
        1 => {
            let action = key_action_word(ev.value);
            if ev.code >= 0x100 {
                format!("input: {} btn {} {}", input_kind_word(ev.kind), ev.code, action)
            } else {
                format!("input: {} key {} {}", input_kind_word(ev.kind), ev.code, action)
            }
        }
        // EV_REL: a relative axis delta.
        2 => format!(
            "input: {} rel {} {}",
            input_kind_word(ev.kind),
            ev.code,
            ev.value
        ),
        // EV_ABS: an absolute axis position.
        3 => format!(
            "input: {} abs {} {}",
            input_kind_word(ev.kind),
            ev.code,
            ev.value
        ),
        _ => format!(
            "input: unknown kind {} type {} code {} value {}",
            ev.kind, ev.ev_type, ev.code, ev.value
        ),
    }
}

/// `input [count]` (Desktop Phase 1): poll `input_poll` and
/// print one line per queued event (see [`format_input_event`]),
/// then return to the prompt on its own — after `count` events
/// (`None` for the default 10; a count argument is parsed here
/// and clamped to 1..=[`INPUT_MAX_COUNT`], an unparsable one
/// prints the usage line), after [`INPUT_TIMEOUT_MS`] of
/// `uptime`, or after [`INPUT_MAX_EMPTY_POLLS`] consecutive
/// empty polls. Empty polls yield, so other tasks run while the
/// capture waits. A poll error (no input device is `ENOSYS` on
/// x86) prints `input: <error>` and returns at once — no done
/// line in that case, the error line is the terminator.
pub fn input(sys: &mut Syscalls, count: Option<&str>) {
    let max_events = match count {
        None => INPUT_DEFAULT_COUNT,
        Some(s) => match s.parse::<usize>() {
            Ok(n) => n.clamp(1, INPUT_MAX_COUNT),
            Err(_) => {
                uprintln!(sys, "usage: input [count] (1..=64, default 10)");
                return;
            }
        },
    };
    let start = sys.uptime().unwrap_or(0);
    let deadline = start.saturating_add(INPUT_TIMEOUT_MS);
    let mut seen = 0usize;
    let mut empty = 0u32;
    loop {
        match sys.input_poll() {
            Ok(Some(ev)) => {
                uprintln!(sys, "{}", format_input_event(&ev));
                seen += 1;
                empty = 0;
                if seen >= max_events {
                    break;
                }
            }
            Ok(None) => {
                empty += 1;
                if empty >= INPUT_MAX_EMPTY_POLLS {
                    break;
                }
                if sys.uptime().unwrap_or(0) >= deadline {
                    break;
                }
                let _ = sys.yield_now();
            }
            Err(e) => {
                uprintln!(sys, "input: {}", e);
                return;
            }
        }
    }
    uprintln!(
        sys,
        "input: done ({} event{})",
        seen,
        if seen == 1 { "" } else { "s" }
    );
}

/// The `rect` builtin's pixel scratch (Desktop Phase 2): one
/// max-size surface (256x256 Bgr words). The shell heap is 64 KiB;
/// a 200x150 rect alone is 120 KiB of pixels, and a max-size one
/// is 256 KiB — so the pixels live here, in the shell's BSS, not
/// on the heap. Single-threaded shell task; the lock only guards
/// parallel host tests (two `rect` calls racing the same static
/// would interleave their fills).
static RECT_LOCK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static mut RECT_PIXELS: [u32; (MAX_SURFACE_W * MAX_SURFACE_H) as usize] =
    [0; (MAX_SURFACE_W * MAX_SURFACE_H) as usize];

/// Parse a colour for `rect`: a name (`red`, `green`, `blue`,
/// `yellow`, `cyan`, `magenta`, `orange`, `purple`, `white`,
/// `black`, `gray`/`grey`) or `#rrggbb` hex. Case-insensitive.
/// Returns the (r, g, b) triple, or `None` for an unknown colour.
pub fn parse_color(s: &str) -> Option<(u8, u8, u8)> {
    match s.to_ascii_lowercase().as_str() {
        "black" => Some((0, 0, 0)),
        "white" => Some((255, 255, 255)),
        "red" => Some((255, 0, 0)),
        "green" => Some((0, 255, 0)),
        "blue" => Some((0, 0, 255)),
        "yellow" => Some((255, 255, 0)),
        "cyan" => Some((0, 255, 255)),
        "magenta" => Some((255, 0, 255)),
        "orange" => Some((255, 165, 0)),
        "purple" => Some((128, 0, 128)),
        "gray" | "grey" => Some((128, 128, 128)),
        _ => {
            // `#rrggbb`: exactly 7 chars, hex digits after the `#`.
            let hex = s.strip_prefix('#')?;
            if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r, g, b))
        }
    }
}

/// Pack an (r, g, b) triple into one Bgr pixel word (the
/// framebuffer's format — blue in the low byte, red in the third),
/// the same packing the compositor uses.
const fn pack_bgr(color: (u8, u8, u8)) -> u32 {
    (color.2 as u32) | ((color.1 as u32) << 8) | ((color.0 as u32) << 16)
}

/// `rect <x> <y> <w> <h> <color>` (Desktop Phase 2): submit a
/// solid-colour surface to the compositor through the kernel relay
/// pool (`surface_submit`, id 0 = allocate) and print its id:
///
/// ```text
/// rustos> rect 100 100 200 150 red
/// rect: surface 1 (200x150 at 100,100)
/// ```
///
/// The surface appears on screen (the compositor composites it
/// over the background). `args` is the five words after `rect`
/// (the shell splits them). A bad argument count, a non-number, a
/// zero or oversize rect (1..=256 per side — the pool's cap), or
/// an unknown colour prints the usage / error line and submits
/// nothing. A submit failure (no compositor running yet is
/// `-ENOSPC` only when the pool is full — the pool itself does not
/// need a compositor) prints `rect: <error>`. The surface's z is
/// 0 (the compositor draws client surfaces over its own test
/// rectangles, in z order among themselves).
pub fn rect(sys: &mut Syscalls, args: &[&str]) {
    if args.len() != 5 {
        uprintln!(sys, "usage: rect <x> <y> <w> <h> <color>");
        return;
    }
    let parse = |s: &str| s.parse::<u32>();
    let (x, y, w, h) = match (parse(args[0]), parse(args[1]), parse(args[2]), parse(args[3])) {
        (Ok(x), Ok(y), Ok(w), Ok(h)) => (x, y, w, h),
        _ => {
            uprintln!(sys, "usage: rect <x> <y> <w> <h> <color>");
            return;
        }
    };
    if w == 0 || h == 0 || w > MAX_SURFACE_W || h > MAX_SURFACE_H {
        uprintln!(sys, "rect: size out of range (1..=256 per side)");
        return;
    }
    let Some(color) = parse_color(args[4]) else {
        uprintln!(sys, "rect: unknown color '{}'", args[4]);
        return;
    };
    // Fill the static scratch with the solid colour, then submit
    // it — the lock guards the static across the fill + submit
    // (the submit reads the scratch through the syscall).
    while RECT_LOCK
        .compare_exchange(
            false,
            true,
            core::sync::atomic::Ordering::Acquire,
            core::sync::atomic::Ordering::Relaxed,
        )
        .is_err()
    {
        core::hint::spin_loop();
    }
    let result = {
        // SAFETY: the lock is held, so no other caller touches the
        // static; single-threaded shell task, so nothing else can
        // observe it mid-fill either.
        let pixels = unsafe { &mut *core::ptr::addr_of_mut!(RECT_PIXELS) };
        let word = pack_bgr(color);
        pixels[..(w * h) as usize].fill(word);
        let bytes = unsafe {
            core::slice::from_raw_parts(
                pixels.as_ptr() as *const u8,
                (w * h * 4) as usize,
            )
        };
        sys.surface_submit(0, x, y, w, h, 0, bytes)
    };
    RECT_LOCK.store(false, core::sync::atomic::Ordering::Release);
    match result {
        Ok(id) => uprintln!(sys, "rect: surface {} ({}x{} at {},{})", id, w, h, x, y),
        Err(e) => uprintln!(sys, "rect: {}", e),
    }
}

/// The last component of a path, without a trailing slash:
/// `"/hello.txt"` -> `"hello.txt"`, `"hello.txt"` -> `"hello.txt"`.
/// Used for `ls` on a file (Unix prints the basename).
pub fn basename(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustos_libc::{MockBackend, SYS_CLOSE, SYS_OPEN};

    /// A mock ready for coreutils: writes report their full length
    /// (`default_return` 4096), so `mock.output` captures whole
    /// lines; opens and file reads are scripted per test.
    fn mock() -> MockBackend {
        let mut m = MockBackend::new();
        m.default_return = 4096;
        m
    }

    fn output(m: &MockBackend) -> String {
        String::from_utf8_lossy(&m.output).into_owned()
    }

    #[test]
    fn ls_lists_sorted_one_per_line_and_closes() {
        let mut m = mock();
        m.push_open_fd(3);
        // Creation order in the mock is unsorted on purpose: the
        // sort in `ls` is what orders the output.
        m.push_file_read(b"hello.txt\n");
        m.push_file_read(b"etc/\n");
        m.push_file_read(b"README.txt\n");
        {
            let mut sys = Syscalls::new(&mut m);
            ls(&mut sys, Some("/"));
        }
        assert_eq!(output(&m), "README.txt\netc/\nhello.txt\n");
        // The open carried O_DIRECTORY, and the fd was closed.
        assert_eq!(m.calls_for(SYS_OPEN).len(), 1);
        assert_eq!(m.calls_for(SYS_OPEN)[0].a1, O_DIRECTORY as u64);
        assert_eq!(m.open_paths, vec![b"/".to_vec()]);
        assert_eq!(m.calls_for(SYS_CLOSE).len(), 1);
        assert_eq!(m.calls_for(SYS_CLOSE)[0].a0, 3);
    }

    #[test]
    fn ls_defaults_to_root() {
        let mut m = mock();
        m.push_open_fd(3);
        m.push_file_read(b""); // empty dir: EOF at once
        {
            let mut sys = Syscalls::new(&mut m);
            ls(&mut sys, None);
        }
        assert_eq!(m.open_paths, vec![b"/".to_vec()]);
        assert_eq!(output(&m), "");
    }

    #[test]
    fn ls_missing_reports_no_such_file() {
        let mut m = mock();
        m.push_open_fd(-2);
        {
            let mut sys = Syscalls::new(&mut m);
            ls(&mut sys, Some("/nope"));
        }
        assert_eq!(output(&m), "ls: /nope: No such file or directory\n");
        assert_eq!(m.calls_for(SYS_CLOSE).len(), 0);
    }

    #[test]
    fn ls_on_a_file_prints_just_the_basename() {
        let mut m = mock();
        m.push_open_fd(-20);
        {
            let mut sys = Syscalls::new(&mut m);
            ls(&mut sys, Some("/hello.txt"));
        }
        assert_eq!(output(&m), "hello.txt\n");
    }

    #[test]
    fn basename_strips_dirs_and_trailing_slashes() {
        assert_eq!(basename("/hello.txt"), "hello.txt");
        assert_eq!(basename("hello.txt"), "hello.txt");
        assert_eq!(basename("/etc/motd"), "motd");
        assert_eq!(basename("/etc/"), "etc");
    }

    #[test]
    fn cat_streams_chunks_verbatim_and_closes() {
        let mut m = mock();
        m.push_open_fd(3);
        m.push_file_read(b"Hello ");
        m.push_file_read(b"from RustOS!\n");
        {
            let mut sys = Syscalls::new(&mut m);
            cat(&mut sys, Some("/hello.txt"));
        }
        assert_eq!(output(&m), "Hello from RustOS!\n");
        assert_eq!(m.open_paths, vec![b"/hello.txt".to_vec()]);
        assert_eq!(m.calls_for(SYS_CLOSE).len(), 1);
        // No newline is added: a file without a trailing newline
        // prints without one.
        let mut m = mock();
        m.push_open_fd(3);
        m.push_file_read(b"no-newline");
        {
            let mut sys = Syscalls::new(&mut m);
            cat(&mut sys, Some("/x"));
        }
        assert_eq!(output(&m), "no-newline");
    }

    #[test]
    fn cat_errors_and_usage() {
        let mut m = mock();
        m.push_open_fd(-2);
        {
            let mut sys = Syscalls::new(&mut m);
            cat(&mut sys, Some("/missing"));
        }
        assert_eq!(output(&m), "cat: /missing: No such file or directory\n");
        let mut m = mock();
        m.push_open_fd(-21);
        {
            let mut sys = Syscalls::new(&mut m);
            cat(&mut sys, Some("/etc"));
        }
        assert_eq!(output(&m), "cat: /etc: Is a directory\n");
        let mut m = mock();
        {
            let mut sys = Syscalls::new(&mut m);
            cat(&mut sys, None);
        }
        assert_eq!(output(&m), "usage: cat <path>\n");
        assert!(m.calls_for(SYS_OPEN).is_empty());
    }

    #[test]
    fn uname_and_clear() {
        let mut m = mock();
        {
            let mut sys = Syscalls::new(&mut m);
            uname(&mut sys);
            clear(&mut sys);
        }
        assert_eq!(output(&m), "RustOS 0.1.0 x86_64 rustos\n\x1b[2J\x1b[H");
        assert_eq!(UNAME_STRING, "RustOS 0.1.0 x86_64 rustos");
        assert_eq!(VERSION, "RustOS 0.1.0");
    }

    #[test]
    fn write_creates_and_writes_text_plus_newline() {
        // Batch 15: open with O_WRONLY|O_CREAT|O_TRUNC, write
        // "hello rustos" + "\n" (13 bytes) to the fd, close it,
        // and print nothing on success.
        let mut m = mock();
        m.default_return = 13;
        m.push_open_fd(3);
        {
            let mut sys = Syscalls::new(&mut m);
            write(&mut sys, Some("/note.txt"), "hello rustos");
        }
        assert_eq!(output(&m), "");
        assert_eq!(m.open_paths, vec![b"/note.txt".to_vec()]);
        assert_eq!(m.calls_for(SYS_OPEN).len(), 1);
        assert_eq!(
            m.calls_for(SYS_OPEN)[0].a1,
            (O_WRONLY | O_CREAT | O_TRUNC) as u64
        );
        let writes = m.calls_for(rustos_libc::SYS_WRITE);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].a0, 3);
        assert_eq!(writes[0].a2, 13);
        assert_eq!(m.calls_for(SYS_CLOSE).len(), 1);
        assert_eq!(m.calls_for(SYS_CLOSE)[0].a0, 3);
    }

    #[test]
    fn write_reports_readonly_nospc_and_short_write() {
        // -EBADF: the disk fs is not mounted (ramdisk root fs).
        let mut m = mock();
        m.push_open_fd(-9);
        {
            let mut sys = Syscalls::new(&mut m);
            write(&mut sys, Some("/note.txt"), "hello rustos");
        }
        assert_eq!(
            output(&m),
            "write: /note.txt: read-only filesystem (disk partition not mounted)\n"
        );
        // -ENOSPC: the disk partition is full.
        let mut m = mock();
        m.push_open_fd(-28);
        {
            let mut sys = Syscalls::new(&mut m);
            write(&mut sys, Some("/note.txt"), "hello rustos");
        }
        assert_eq!(
            output(&m),
            "write: /note.txt: No space left on device\n"
        );
        // Short write: the kernel wrote fewer bytes than asked.
        // Scripted (not default_return): a default of 5 would
        // truncate the error line the mock captures from stdout.
        let mut m = mock();
        m.push_returns(&[5]);
        m.push_open_fd(3);
        {
            let mut sys = Syscalls::new(&mut m);
            write(&mut sys, Some("/note.txt"), "hello rustos");
        }
        assert_eq!(
            output(&m),
            "write: /note.txt: short write (5 of 13 bytes)\n"
        );
        assert_eq!(m.calls_for(SYS_CLOSE).len(), 1);
    }

    #[test]
    fn write_usage_on_missing_path_or_text() {
        let mut m = mock();
        {
            let mut sys = Syscalls::new(&mut m);
            write(&mut sys, None, "hello");
            write(&mut sys, Some("/note.txt"), "");
        }
        assert_eq!(
            output(&m),
            "usage: write <path> <text>\nusage: write <path> <text>\n"
        );
        assert!(m.calls_for(SYS_OPEN).is_empty());
    }

    #[test]
    fn parse_ipv4_accepts_dotted_quads_only() {
        assert_eq!(parse_ipv4("10.0.2.2"), Some([10, 0, 2, 2]));
        assert_eq!(parse_ipv4("0.0.0.0"), Some([0, 0, 0, 0]));
        assert_eq!(parse_ipv4("255.255.255.255"), Some([255, 255, 255, 255]));
        assert_eq!(parse_ipv4("10.0.2"), None);
        assert_eq!(parse_ipv4("10.0.2.2.1"), None);
        assert_eq!(parse_ipv4("10.0.2.256"), None);
        assert_eq!(parse_ipv4("10.0.2.x"), None);
        assert_eq!(parse_ipv4("10.0.2."), None);
        assert_eq!(parse_ipv4(""), None);
        assert_eq!(parse_ipv4("10.0.2.02"), Some([10, 0, 2, 2]));
    }

    #[test]
    fn ping_prints_the_rtt_and_packs_the_target() {
        use rustos_libc::SYS_PING;
        let mut m = mock();
        m.push_returns(&[3]);
        {
            let mut sys = Syscalls::new(&mut m);
            ping(&mut sys, Some("10.0.2.2"));
        }
        assert_eq!(output(&m), "reply from 10.0.2.2: time=3 ms\n");
        let calls = m.calls_for(SYS_PING);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].a0, 0x0a000202);
    }

    #[test]
    fn ping_defaults_to_the_gateway() {
        use rustos_libc::SYS_PING;
        let mut m = mock();
        m.push_returns(&[1]);
        {
            let mut sys = Syscalls::new(&mut m);
            ping(&mut sys, None);
        }
        assert_eq!(output(&m), "reply from 10.0.2.2: time=1 ms\n");
        assert_eq!(m.calls_for(SYS_PING)[0].a0, 0x0a000202);
    }

    #[test]
    fn ping_bad_address_prints_usage_and_never_traps() {
        use rustos_libc::SYS_PING;
        let mut m = mock();
        {
            let mut sys = Syscalls::new(&mut m);
            ping(&mut sys, Some("10.0.2.256"));
            ping(&mut sys, Some("gateway"));
        }
        assert_eq!(
            output(&m),
            "usage: ping [ip] (e.g. ping 10.0.2.2)\nusage: ping [ip] (e.g. ping 10.0.2.2)\n"
        );
        assert!(m.calls_for(SYS_PING).is_empty());
    }

    #[test]
    fn ping_errors_print_plain_lines() {
        // One mock per error: a write consumes the next
        // scripted return, so three errors in one mock would
        // mis-assign the returns.
        for (ret, line) in [
            (-38, "ping: no network device\n"),
            (-113, "ping: 10.0.2.2: host unreachable (no ARP reply)\n"),
            (-110, "ping: 10.0.2.2: timed out (no ICMP reply)\n"),
        ] {
            let mut m = mock();
            m.push_returns(&[ret]);
            {
                let mut sys = Syscalls::new(&mut m);
                ping(&mut sys, Some("10.0.2.2"));
            }
            assert_eq!(output(&m), line);
        }
    }

    #[test]
    fn format_input_event_covers_every_shape() {
        // The documented line format, one shape per case —
        // pure, so events are built by hand here (the host
        // mock cannot deliver distinct events through
        // `input_poll`: a scripted `1` only ever yields the
        // zero event, so the poll loop below is tested through
        // a scripted backend instead).
        use rustos_libc::{INPUT_KIND_KEYBOARD, INPUT_KIND_MOUSE, INPUT_KIND_UNKNOWN};
        // EV_KEY, keyboard: press / release / autorepeat.
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 1)),
            "input: keyboard key 30 press"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 0)),
            "input: keyboard key 30 release"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 2)),
            "input: keyboard key 30 repeat"
        );
        // EV_KEY with an out-of-range value prints the value.
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 3)),
            "input: keyboard key 30 value 3"
        );
        // EV_KEY at/above BTN_MISC is a button, not a key.
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_MOUSE, 1, 272, 1)),
            "input: mouse btn 272 press"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_MOUSE, 1, 273, 0)),
            "input: mouse btn 273 release"
        );
        // EV_REL / EV_ABS carry the signed value verbatim.
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_MOUSE, 2, 0, -5)),
            "input: mouse rel 0 -5"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_MOUSE, 2, 8, -1)),
            "input: mouse rel 8 -1"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_MOUSE, 3, 0, 512)),
            "input: mouse abs 0 512"
        );
        // EV_SYN report, and a non-report SYN code.
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_UNKNOWN, 0, 0, 0)),
            "input: syn report"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_UNKNOWN, 0, 3, 0)),
            "input: syn 3"
        );
        // Anything else prints as-is, never crashes: an LED
        // event, an MSC event, and a wholly unknown kind.
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_KEYBOARD, 17, 1, 1)),
            "input: unknown kind 1 type 17 code 1 value 1"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(INPUT_KIND_MOUSE, 4, 4, 458792)),
            "input: unknown kind 2 type 4 code 4 value 458792"
        );
        assert_eq!(
            format_input_event(&InputEvent::new(9, 99, 7, -3)),
            "input: unknown kind 9 type 99 code 7 value -3"
        );
        // The zero event (what a scripted mock `1` delivers)
        // is a SYN report, not a crash.
        assert_eq!(
            format_input_event(&InputEvent::default()),
            "input: syn report"
        );
    }

    /// One scripted `input_poll` step for the backend below.
    #[derive(Clone, Debug)]
    enum PollStep {
        /// Deliver this event (return 1, bytes in the buffer).
        Event(InputEvent),
        /// The queue is empty (`-EAGAIN`).
        Empty,
        /// The poll fails with this (negative) errno.
        Error(i64),
    }

    /// A backend that scripts `input_poll` properly (the plain
    /// mock cannot deliver distinct events — see the formatter
    /// test): `SYS_INPUT_POLL` pops the next [`PollStep`], or
    /// `-EAGAIN` once the script runs out; `SYS_UPTIME`
    /// advances 250 ms per call, so the 2 s deadline is hit
    /// after eight empty polls; writes are captured; yields
    /// are counted; everything else returns `default_return`.
    struct ScriptedBackend {
        polls: std::collections::VecDeque<PollStep>,
        pub output: Vec<u8>,
        pub yields: usize,
        pub uptime_ms: u64,
        default_return: i64,
    }

    impl ScriptedBackend {
        fn new(polls: Vec<PollStep>) -> Self {
            Self {
                polls: polls.into(),
                output: Vec::new(),
                yields: 0,
                uptime_ms: 0,
                default_return: 4096,
            }
        }
    }

    impl rustos_libc::SyscallBackend for ScriptedBackend {
        fn syscall(&mut self, number: u64, a0: u64, a1: u64, a2: u64) -> i64 {
            use rustos_libc::{FD_STDERR, SYS_INPUT_POLL, SYS_UPTIME, SYS_WRITE, SYS_YIELD};
            match number {
                SYS_WRITE if a0 == FD_STDOUT || a0 == FD_STDERR => {
                    let n = (a2 as usize).min(4096);
                    let bytes = unsafe { core::slice::from_raw_parts(a1 as *const u8, n) };
                    self.output.extend_from_slice(bytes);
                    n as i64
                }
                SYS_INPUT_POLL => match self.polls.pop_front() {
                    Some(PollStep::Event(ev)) => {
                        // input_poll(buf, len): the buffer is a0,
                        // the length a1 — NOT the read(fd, buf,
                        // len) shape, where the buffer is a1.
                        // (Writing to a1 here segfaulted: a1 is
                        // the length 12, not a pointer.)
                        let bytes = ev.to_bytes();
                        let n = (a1 as usize).min(bytes.len());
                        let buf = unsafe {
                            core::slice::from_raw_parts_mut(a0 as *mut u8, n)
                        };
                        buf.copy_from_slice(&bytes[..n]);
                        1
                    }
                    Some(PollStep::Empty) | None => -11,
                    Some(PollStep::Error(e)) => e,
                },
                SYS_UPTIME => {
                    let now = self.uptime_ms;
                    self.uptime_ms += 250;
                    now as i64
                }
                SYS_YIELD => {
                    self.yields += 1;
                    0
                }
                _ => self.default_return,
            }
        }
    }

    fn run_input(polls: Vec<PollStep>, count: Option<&str>) -> (ScriptedBackend, String) {
        let mut backend = ScriptedBackend::new(polls);
        {
            let mut sys = Syscalls::new(&mut backend);
            input(&mut sys, count);
        }
        let out = String::from_utf8_lossy(&backend.output).into_owned();
        (backend, out)
    }

    #[test]
    fn input_prints_queued_events_then_times_out() {
        use rustos_libc::{INPUT_KIND_KEYBOARD, INPUT_KIND_MOUSE};
        // Three events, with empty polls between them (an
        // empty queue mid-capture is skipped, not fatal), then
        // an empty queue: the capture prints all three, yields
        // while waiting, and ends on the uptime deadline —
        // returning to the prompt on its own with the done line.
        let (backend, out) = run_input(
            vec![
                PollStep::Empty,
                PollStep::Event(InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 1)),
                PollStep::Empty,
                PollStep::Event(InputEvent::new(INPUT_KIND_MOUSE, 2, 0, -5)),
                PollStep::Event(InputEvent::new(INPUT_KIND_MOUSE, 1, 272, 1)),
            ],
            None,
        );
        assert_eq!(
            out,
            "input: keyboard key 30 press\ninput: mouse rel 0 -5\ninput: mouse btn 272 press\ninput: done (3 events)\n",
            "output: {out}"
        );
        assert!(backend.yields > 0);
    }

    #[test]
    fn input_count_argument_caps_the_capture() {
        use rustos_libc::{INPUT_KIND_KEYBOARD, INPUT_KIND_MOUSE};
        // `input 2` stops after two events even though a third
        // is queued — and never waits for the deadline (no
        // yields at all: it never polled an empty queue).
        let (backend, out) = run_input(
            vec![
                PollStep::Event(InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30, 1)),
                PollStep::Event(InputEvent::new(INPUT_KIND_MOUSE, 2, 0, -5)),
                PollStep::Event(InputEvent::new(INPUT_KIND_MOUSE, 1, 272, 1)),
            ],
            Some("2"),
        );
        assert_eq!(
            out,
            "input: keyboard key 30 press\ninput: mouse rel 0 -5\ninput: done (2 events)\n",
            "output: {out}"
        );
        assert_eq!(backend.yields, 0);
    }

    #[test]
    fn input_default_count_is_ten_and_large_counts_clamp() {
        use rustos_libc::INPUT_KIND_KEYBOARD;
        // Twelve events queued, no argument: the default 10
        // stop the capture; the last two are never printed.
        let polls: Vec<PollStep> = (0..12)
            .map(|i| PollStep::Event(InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30 + i, 1)))
            .collect();
        let (_, out) = run_input(polls, None);
        assert!(out.contains("input: keyboard key 39 press\n"), "output: {out}");
        assert!(!out.contains("key 40 press"), "output: {out}");
        assert!(out.contains("input: done (10 events)\n"), "output: {out}");
        // `input 100` clamps to 64: twelve events print, then
        // the deadline ends it (no 13th event exists).
        let polls: Vec<PollStep> = (0..12)
            .map(|i| PollStep::Event(InputEvent::new(INPUT_KIND_KEYBOARD, 1, 30 + i, 1)))
            .collect();
        let (_, out) = run_input(polls, Some("100"));
        assert!(out.contains("input: done (12 events)\n"), "output: {out}");
    }

    #[test]
    fn input_empty_queue_times_out_with_zero_events() {
        // Nothing ever queued: the capture waits out the 2 s
        // window (eight 250 ms uptime steps) and reports zero.
        let (_, out) = run_input(vec![], None);
        assert_eq!(out, "input: done (0 events)\n", "output: {out}");
    }

    #[test]
    fn input_bad_count_prints_usage_and_never_polls() {
        let (backend, out) = run_input(vec![], Some("abc"));
        assert_eq!(out, "usage: input [count] (1..=64, default 10)\n", "output: {out}");
        assert_eq!(backend.yields, 0);
    }

    #[test]
    fn input_poll_error_prints_the_error_and_returns() {
        // No input device (`-ENOSYS`, the x86 answer): the
        // error line is the whole output — no done line, no
        // hang, no yield.
        let (backend, out) = run_input(vec![PollStep::Error(-38)], None);
        assert_eq!(out, "input: ENOSYS (38)\n", "output: {out}");
        assert_eq!(backend.yields, 0);
    }

    #[test]
    fn input_unknown_events_print_as_is() {
        use rustos_libc::INPUT_KIND_MOUSE;
        let (_, out) = run_input(
            vec![PollStep::Event(InputEvent::new(INPUT_KIND_MOUSE, 4, 4, 458792))],
            Some("1"),
        );
        assert_eq!(
            out,
            "input: unknown kind 2 type 4 code 4 value 458792\ninput: done (1 event)\n",
            "output: {out}"
        );
    }

    #[test]
    fn parse_color_names_and_hex() {
        assert_eq!(parse_color("red"), Some((255, 0, 0)));
        assert_eq!(parse_color("RED"), Some((255, 0, 0)));
        assert_eq!(parse_color("green"), Some((0, 255, 0)));
        assert_eq!(parse_color("blue"), Some((0, 0, 255)));
        assert_eq!(parse_color("yellow"), Some((255, 255, 0)));
        assert_eq!(parse_color("cyan"), Some((0, 255, 255)));
        assert_eq!(parse_color("magenta"), Some((255, 0, 255)));
        assert_eq!(parse_color("orange"), Some((255, 165, 0)));
        assert_eq!(parse_color("purple"), Some((128, 0, 128)));
        assert_eq!(parse_color("white"), Some((255, 255, 255)));
        assert_eq!(parse_color("black"), Some((0, 0, 0)));
        assert_eq!(parse_color("gray"), Some((128, 128, 128)));
        assert_eq!(parse_color("grey"), Some((128, 128, 128)));
        assert_eq!(parse_color("#C0392B"), Some((0xC0, 0x39, 0x2B)));
        assert_eq!(parse_color("#c0392b"), Some((0xC0, 0x39, 0x2B)));
        assert_eq!(parse_color("#000000"), Some((0, 0, 0)));
        assert_eq!(parse_color("pink"), None);
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("#1234567"), None);
        assert_eq!(parse_color("#zzzzzz"), None);
        assert_eq!(parse_color("123456"), None);
        assert_eq!(parse_color(""), None);
    }

    #[test]
    fn rect_submits_a_solid_surface_and_prints_its_id() {
        // Desktop Phase 2: `rect 100 100 200 150 red` traps once
        // (surface_submit, id 0 = allocate, packed geometry, a
        // non-null pixel buffer) and prints the id the kernel
        // returns — the mock's default return is the id here.
        use rustos_libc::{syscall::pack_surface_geom, SYS_SURFACE_SUBMIT};
        let mut m = mock();
        m.push_return(1);
        let mut sys = Syscalls::new(&mut m);
        rect(&mut sys, &["100", "100", "200", "150", "red"]);
        drop(sys);
        assert_eq!(output(&m), "rect: surface 1 (200x150 at 100,100)\n", "output");
        assert_eq!(m.calls.len(), 2, "one submit trap + one write");
        let call = &m.calls[0];
        assert_eq!(call.number, SYS_SURFACE_SUBMIT);
        assert_eq!(call.a0, 0, "id 0 allocates");
        assert_eq!(call.a1, pack_surface_geom(100, 100, 200, 150, 0));
        assert_ne!(call.a2, 0, "a pixel buffer pointer");
    }

    #[test]
    fn rect_rejects_bad_args_without_trapping() {
        // Wrong count, non-numbers, zero / oversize rects, and
        // unknown colours all print a usage or error line and
        // never reach the kernel.
        use rustos_libc::SYS_SURFACE_SUBMIT;
        for args in [
            vec![],
            vec!["100", "100", "200"],
            vec!["100", "100", "200", "150", "red", "extra"],
            vec!["x", "100", "200", "150", "red"],
            vec!["100", "100", "0", "150", "red"],
            vec!["100", "100", "200", "0", "red"],
            vec!["100", "100", "257", "150", "red"],
            vec!["100", "100", "200", "257", "red"],
            vec!["100", "100", "200", "150", "pink"],
        ] {
            let mut m = mock();
            let mut sys = Syscalls::new(&mut m);
            rect(&mut sys, &args);
            drop(sys);
            assert!(
                !m.calls.iter().any(|c| c.number == SYS_SURFACE_SUBMIT),
                "args {args:?} must not trap"
            );
            assert!(!output(&m).is_empty(), "args {args:?} must print something");
        }
        // The max-size rect (256x256) is accepted.
        let mut m = mock();
        m.push_return(3);
        let mut sys = Syscalls::new(&mut m);
        rect(&mut sys, &["0", "0", "256", "256", "#00ff00"]);
        drop(sys);
        assert_eq!(output(&m), "rect: surface 3 (256x256 at 0,0)\n", "output");
    }

    #[test]
    fn rect_submit_failure_prints_the_error() {
        // The pool is full (`-ENOSPC`, the kernel's answer): the
        // error line is the whole output, no surface id.
        let mut m = mock();
        m.push_return(-28);
        let mut sys = Syscalls::new(&mut m);
        rect(&mut sys, &["10", "10", "50", "50", "blue"]);
        drop(sys);
        assert_eq!(output(&m), "rect: ENOSPC (28)\n", "output");
    }
}
