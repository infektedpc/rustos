//! Freestanding entry point for the RustOS userspace compositor
//! (Desktop Phase 2).
//!
//! The kernel enters this program in ring 3 through an `iretq`
//! frame (see `rustos_kernel::userspace`): `RIP` is `_start`, `CS`
//!/`SS` are the user segments, and `RSP` points at the [`StartInfo`]
//! the kernel placed on the initial user stack — the heap region
//! the program's allocator needs. `_start` reads it from `[rsp]`
//! and hands it to [`rustos_libc::start`], which installs the heap
//! and runs [`rustos_compositor::main`] — here, [`main`] below.
//!
//! On riscv64 the entry is the same shape, one arch over: the
//! kernel enters in U-mode through an `sret` frame, `sp` points at
//! the [`StartInfo`], and the riscv `_start` below reads it from
//! `[sp]`.
//!
//! Entry stack alignment: the kernel sets the initial user `RSP`
//! to the compositor slot's stack top minus 24 (0x17fffe8), i.e. 8
//! mod 16 — the System V entry alignment — with the 16-byte
//! [`StartInfo`] at `[rsp]` and 8 bytes of slack above it; on
//! riscv64 the initial `sp` is the stack top minus 16
//! (0x863ffff0), 16-aligned with the [`StartInfo`] at `[sp]`.
//!
//! `_start` MUST be naked (see `rustos-sh/src/bin/sh.rs`): a plain
//! Rust function is NOT a correct `_start` here, however right the
//! alignment looks. The compiler emits the prologue before any user
//! code runs, so an `asm!("mov {}, rsp")` in a normal function reads
//! the POST-prologue `rsp` — and the `StartInfo` read lands below
//! the real one (the Batch 8 lesson: hello died on its first run
//! with `#PF` at 0x400fc6 for exactly this). The naked `_start`
//! reads `[rsp]` with no prologue in the way, and `jmp`s (not
//! `call`s) into [`rustos_libc::start`], so `start` sees the entry
//! `rsp` exactly as a normal callee entry expects it.
//!
//! # The two statics
//!
//! The compositor's staging buffer and its surface-read scratch
//! are statics, not heap allocations: the program heap is 64 KiB,
//! a full 1024x768 staging frame is 3 MiB, and one surface read
//! (header + 256x256 pixels) is ~256 KiB. Both live in the BSS
//! (inside the 4 MiB image region — the binary is ~3.5 MiB total),
//! never on the heap. The scratch is shared between two jobs at
//! different times — surface reads, then the damage blit — never
//! both at once.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use core::panic::PanicInfo;
use rustos_compositor::{
    copy_rect_bytes, draw_panel, panel_rect, staging_info, Compositor, DamageTracker, Rect,
    Surface, SurfaceView, SCRATCH_LEN, SCREEN_HEIGHT, SCREEN_WIDTH, TEST_RECT_A, TEST_RECT_B,
};
use rustos_fb::Framebuffer;
use rustos_libc::{default_backend, Error, Syscalls};
use rustos_syscall::{
    SurfaceHeader, TaskInfo, INPUT_KIND_MOUSE, MAX_SURFACES, SURFACE_HEADER_LEN,
};

/// The staging framebuffer: one Bgr word per screen pixel, in the
/// BSS (see the module docs). The binary builds a [`Framebuffer`]
/// over it each frame and blits damage out of it.
static mut STAGING: [u32; (SCREEN_WIDTH * SCREEN_HEIGHT) as usize] =
    [0; (SCREEN_WIDTH * SCREEN_HEIGHT) as usize];

/// The shared surface-read / blit scratch: one surface header plus
/// the largest surface's pixels (see [`SCRATCH_LEN`]). One static
/// buffer, two jobs at different times (see the module docs).
static mut SCRATCH: [u8; SCRATCH_LEN] = [0; SCRATCH_LEN];

/// evdev event type for relative motion (`EV_REL`, Linux
/// `input-event-codes.h` — the same source as the shell's keymap).
const EV_REL: u16 = 2;
/// evdev relative-axis code for the X axis (`REL_X`).
const REL_X: u16 = 0;
/// evdev relative-axis code for the Y axis (`REL_Y`).
const REL_Y: u16 = 1;
/// evdev event type for keys and buttons (`EV_KEY`).
const EV_KEY: u16 = 1;
/// evdev button code for the left mouse button (`BTN_LEFT`).
const BTN_LEFT: u16 = 0x110;

/// Most apps the panel lists (Desktop Phase 3): the live
/// userspace tasks are init, sh, hello, the compositor, and the
/// terminal — 16 leaves room for a few more without growing the
/// panel's stack buffer (16 * 24 bytes).
const PANEL_MAX_APPS: usize = 16;

/// The panel's cached state (Desktop Phase 3): the last
/// `task_list` result, the focused pid as the compositor
/// understands it, and the uptime second the panel was last
/// refreshed for. Refreshed once per second (the uptime readout
/// only changes then), not once per frame — a `task_list` per
/// frame would be a syscall per frame for a readout that ticks
/// in seconds.
struct PanelState {
    /// The apps from the last `task_list`, in pid order.
    apps: [TaskInfo; PANEL_MAX_APPS],
    /// How many entries of `apps` are live.
    n_apps: usize,
    /// The focused pid (the terminal at boot — it calls
    /// `focus_set(getpid())` at startup — then whatever the
    /// last click focused, or `None` when nothing is focused).
    focused_pid: Option<u32>,
    /// The uptime second of the last refresh.
    last_second: u64,
    /// The uptime (ms) of the last refresh, for the readout.
    last_uptime_ms: u64,
}

impl PanelState {
    fn new() -> Self {
        Self {
            apps: [TaskInfo::default(); PANEL_MAX_APPS],
            n_apps: 0,
            focused_pid: None,
            last_second: u64::MAX,
            last_uptime_ms: 0,
        }
    }

    /// The live app entries.
    fn entries(&self) -> &[TaskInfo] {
        &self.apps[..self.n_apps]
    }

    /// The name of `pid` in the cached list, if it is there.
    fn name_of(&self, pid: u32) -> Option<&str> {
        self.entries()
            .iter()
            .find(|t| t.pid == pid as u64)
            .map(|t| t.name_str())
    }
}

/// Refresh the panel state from the kernel (Desktop Phase 3):
/// `task_list` into the cached buffer, then re-derive the
/// focused pid — a focused pid that vanished from the list (the
/// app exited) clears, and a fresh boot with no focus yet takes
/// the terminal (it focuses itself at startup, per the Phase 3
/// contract). Returns `true` when the rendered bar would change
/// (apps, focus, or the uptime second moved) — the caller marks
/// the bar damaged then.
fn refresh_panel(sys: &mut Syscalls, panel: &mut PanelState, uptime_ms: u64) -> bool {
    let second = uptime_ms / 1000;
    let mut changed = second != panel.last_second;
    panel.last_second = second;
    panel.last_uptime_ms = uptime_ms;
    let mut buf = [TaskInfo::default(); PANEL_MAX_APPS];
    if let Ok(n) = sys.task_list(&mut buf) {
        // The kernel caps the count at the buffer length; clamp
        // anyway — a count past the buffer must never panic the
        // compositor (a panic here is a restart, then a give-up
        // after MAX_RESTARTS, and the display is gone).
        let n = n.min(PANEL_MAX_APPS);
        if n != panel.n_apps || buf[..n] != panel.apps[..panel.n_apps] {
            changed = true;
        }
        panel.apps[..n].copy_from_slice(&buf[..n]);
        panel.n_apps = n;
    }
    // The focused pid must still be alive: a dead focus clears
    // (the kernel clears it lazily too — this is the panel's
    // mirror of that rule, so the marker never points at a dead
    // app). A fresh boot with no focus yet takes the terminal.
    match panel.focused_pid {
        Some(pid) if panel.name_of(pid).is_none() => {
            panel.focused_pid = None;
            changed = true;
        }
        _ => {}
    }
    if panel.focused_pid.is_none() {
        let terminal = panel
            .entries()
            .iter()
            .find(|t| t.name_str() == "terminal")
            .map(|t| t.pid as u32);
        if terminal != panel.focused_pid {
            panel.focused_pid = terminal;
            changed = true;
        }
    }
    changed
}

/// Program entry point, entered in ring 3 by the kernel's `iretq`.
/// `RSP` points at the [`StartInfo`] the kernel placed on the
/// initial user stack (heap base + size).
///
/// Naked, by necessity (see the module docs): any prologue would
/// move `rsp` before the `StartInfo` read. The four instructions
/// hand [`rustos_libc::start`] its arguments in registers —
/// `StartInfo` is two eightbytes, so `rdi` = heap base, `rsi` =
/// heap size — plus `main` in `rdx`, and jump (not call) so
/// `start` is entered with the entry `rsp` exactly as a callee
/// entry expects it (8 mod 16). `start` never returns (it exits
/// through the `exit` syscall when `main` returns), so no return
/// address is needed.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn _start() -> ! {
    core::arch::naked_asm!(
        "mov rdi, [rsp]",
        "mov rsi, [rsp + 8]",
        "lea rdx, [rip + {main}]",
        "jmp {start}",
        main = sym main,
        start = sym rustos_libc::start,
    );
}

/// Program entry point, entered in U-mode by the kernel's `sret`
/// frame. Same shape as the x86 `_start`, one arch over: `sp`
/// points at the [`StartInfo`], `a0` = heap base, `a1` = heap
/// size, `a2` = `main`, and `tail` jumps to
/// [`rustos_libc::start`] — which on riscv64 defaults to the
/// `EcallBackend`. The kernel sets the initial user `sp` to the
/// compositor slot's stack top minus 16 (0x863ffff0), i.e.
/// 16-aligned with the 16-byte [`StartInfo`] at `[sp]`.
///
/// # Safety
///
/// The kernel — and only the kernel — may call this: it must be
/// entered in U-mode with `sp` pointing at a valid [`StartInfo`].
/// Any other entry reads garbage as the heap region and corrupts
/// memory. The function never returns.
#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn _start() -> ! {
    core::arch::naked_asm!(
        "ld a0, 0(sp)",
        "ld a1, 8(sp)",
        "la a2, {main}",
        "tail {start}",
        main = sym main,
        start = sym rustos_libc::start,
    );
}

/// A fixed stack buffer that implements [`core::fmt::Write`]:
/// the panic handler formats into this, never the heap — a panic
/// caused by the heap (an allocation failure, like the 256 KiB
/// test-rectangle alloc of fix round 9, item 4) must not need the
/// heap to report itself. Over-long messages truncate at the
/// buffer's end (the location, which comes first, survives).
struct PanicBuf<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl core::fmt::Write for PanicBuf<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let take = bytes.len().min(self.buf.len().saturating_sub(self.len));
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        Ok(())
    }
}

/// Panic in userspace: there is no kernel `println!` to reach, so
/// print the panic message and location to stdout (the serial
/// log — the message is what names the failing line in the boot
/// log instead of a bare exit code), then exit(1) through the
/// syscall backend. The print is allocation-free (see
/// [`PanicBuf`]): a panic inside the panic handler would abort
/// instead of exiting, and init would never learn the code. If
/// the exit itself ever returned (it cannot — the kernel
/// terminates the task), yield forever rather than returning into
/// nowhere.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut backend = default_backend();
    let mut sys = Syscalls::new(&mut backend);
    let mut storage = [0u8; 256];
    let len = {
        let mut w = PanicBuf {
            buf: &mut storage,
            len: 0,
        };
        use core::fmt::Write as _;
        let _ = writeln!(w, "compositor panic: {}", info);
        w.len
    };
    let msg = core::str::from_utf8(&storage[..len]).unwrap_or("compositor panic: <unprintable>\n");
    let _ = sys.print(msg);
    sys.exit(1);
}

/// The compositor's `main`, as [`rustos_libc::start`] calls it:
/// take over the display, paint the first frame, then loop —
/// mouse input, client surfaces, damage, blit — forever.
///
/// Returns 0 on the no-display path, and the compositor exits
/// cleanly instead of restart-looping under init (init does not
/// restart a code-0 exit): on x86 `fb_takeover` is `-ENOSYS`
/// there, and on riscv64 a first-frame `fb_blit` that answers
/// `-ENOSYS` means the GPU never came up — `fb_takeover` only
/// registers the pid, it never checks the GPU, so the blit is
/// the display-presence test. Any other takeover failure exits 1
/// (init restarts it, and the takeover is idempotent for the new
/// pid once the old one is gone).
fn main() -> i32 {
    let mut backend = default_backend();
    let mut sys = Syscalls::new(&mut backend);

    // Take over the display: after this the kernel stops mirroring
    // console prints to the screen (the serial log is unaffected)
    // and only this task may `fb_blit` / `surface_read`.
    match sys.fb_takeover() {
        Ok(()) => {}
        Err(Error::NOSYS) => return 0, // No display (x86): exit cleanly.
        Err(_) => return 1,
    }

    // The staging buffer as bytes (the `Framebuffer` is built over
    // it transiently each frame — see `frame` below — so the
    // borrow ends before the blit reads the same bytes).
    // SAFETY: single-threaded, and the statics are only touched
    // here in `main` — no other reference to them exists.
    let staging_bytes: &mut [u8] = unsafe {
        core::slice::from_raw_parts_mut(
            core::ptr::addr_of_mut!(STAGING) as *mut u8,
            (SCREEN_WIDTH * SCREEN_HEIGHT * 4) as usize,
        )
    };
    let scratch: &mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(SCRATCH) };

    let mut comp = Compositor::new();
    // The two overlapping test rectangles (own surfaces, so there
    // is something on screen before any client submits): brick red
    // at z 0, blue at z 1 over it where they cross.
    let (ax, ay, aw, ah, az, ac) = TEST_RECT_A;
    let (bx, by, bw, bh, bz, bc) = TEST_RECT_B;
    comp.add_surface(Surface::solid(0, ax, ay, aw, ah, az, ac));
    comp.add_surface(Surface::solid(1, bx, by, bw, bh, bz, bc));

    // The panel state (Desktop Phase 3): refreshed once per
    // second from `task_list` — the first refresh runs before
    // the first frame, so the first paint already lists the apps
    // that are up.
    let mut panel = PanelState::new();
    let uptime_ms = sys.uptime().unwrap_or(0);
    let _ = refresh_panel(&mut sys, &mut panel, uptime_ms);

    // First frame: the whole screen (background + test rectangles
    // + pointer), blitted in full — the display keeps the last
    // mirrored console frame until this blit clears it. The panel
    // bar rides on top of the background (see `frame`). A blit
    // that answers `-ENOSYS` means there is no display at all
    // (the GPU never came up — see `main`'s docs), so exit
    // cleanly (code 0) instead of looping forever against a
    // display that is not there. Any other blit outcome is a
    // dropped first frame, not a verdict: `-EAGAIN` (the GPU
    // lock busy) retries on the next damage, like every later
    // frame.
    if let Err(Error::NOSYS) = frame(
        &mut sys,
        &mut comp,
        &mut *staging_bytes,
        &mut *scratch,
        Rect::full_screen(),
        &panel,
    ) {
        let _ = sys.print("compositor: no display, exiting\n");
        return 0;
    }

    // The main loop: one frame per iteration — mouse input
    // (motion + click-to-focus), client surfaces, the panel,
    // damage, blit — forever.
    //
    // Keyboard events NEVER arrive here anymore (Desktop Phase
    // 3): the kernel routes them to the focused pid only, never
    // to the compositor — the Phase 2 bug (a keystroke the
    // compositor dropped never reached the shell) is gone at the
    // routing layer, not by discipline in this loop. The serial
    // shell itself is unaffected (a separate UART ring).
    //
    // The loop yields at the end of every iteration (the shell's
    // cadence: poll, then yield), so an idle compositor costs
    // one yield per frame, not a spin.
    loop {
        let mut damage = DamageTracker::new();

        // Drain the input queue: mouse relative motion moves the
        // pointer (accumulated per frame, one damage rect for the
        // whole move); a left-button press click-to-focuses the
        // topmost client surface under the pointer.
        let mut dx = 0i32;
        let mut dy = 0i32;
        while let Ok(Some(ev)) = sys.input_poll() {
            if ev.kind == INPUT_KIND_MOUSE {
                match ev.ev_type {
                    EV_REL => match ev.code {
                        // Saturating: the drain is unbounded, and
                        // accumulated motion must clamp at the
                        // screen edge, never overflow-panic.
                        REL_X => dx = dx.saturating_add(ev.value),
                        REL_Y => dy = dy.saturating_add(ev.value),
                        _ => {}
                    },
                    EV_KEY if ev.code == BTN_LEFT && ev.value == 1 => {
                        let (px, py) = comp.pointer();
                        if let Some(owner) = comp.hit_test(px, py) {
                            if sys.focus_set(owner as u64).is_ok()
                                && panel.focused_pid != Some(owner)
                            {
                                panel.focused_pid = Some(owner);
                                damage.add(panel_rect());
                                let name = panel.name_of(owner).unwrap_or("?");
                                let _ = sys.print(&format!(
                                    "focus: {} (pid {})\n",
                                    name, owner
                                ));
                            }
                        }
                        // A click on empty background (or the own
                        // test rectangles) focuses nothing — the
                        // focus stays where it was.
                    }
                    _ => {}
                }
            }
        }
        damage.add(comp.move_pointer(dx, dy));

        // Refresh the panel once per second (the uptime readout
        // only changes then): a changed bar is damaged.
        let uptime_ms = sys.uptime().unwrap_or(0);
        if uptime_ms / 1000 != panel.last_second && refresh_panel(&mut sys, &mut panel, uptime_ms)
        {
            damage.add(panel_rect());
        }

        // Probe the relay pool for client surfaces (ids 1..=8 — the
        // compositor discovers surfaces by probing, there is no
        // list syscall). A probe that finds one does a full read:
        // the header is noted (damage) and kept for the draw pass
        // below; a probe that says -ESRCH forgets the surface
        // (damage its old rect). The headers are kept in a fixed
        // array — eight headers, no allocation.
        let mut headers: [Option<SurfaceHeader>; MAX_SURFACES as usize] =
            [None; MAX_SURFACES as usize];
        let mut n_headers = 0usize;
        for id in 1..=MAX_SURFACES as u32 {
            match sys.surface_read(id, &mut []) {
                Ok(_) => match sys.surface_read(id, &mut *scratch) {
                    Ok(_) => {
                        let Some(header_bytes) = scratch.get(..SURFACE_HEADER_LEN) else {
                            continue;
                        };
                        let Ok(header_bytes) = header_bytes.try_into() else {
                            continue;
                        };
                        let header = SurfaceHeader::from_bytes(header_bytes);
                        damage.add(comp.note_surface(&header));
                        headers[n_headers] = Some(header);
                        n_headers += 1;
                    }
                    // Vanished between the probe and the read: the
                    // next frame's probe forgets it (and damages
                    // its old rect then).
                    Err(_) => {}
                },
                // Unknown id: forget it if it was known (damage
                // its old rect so the background repaints).
                Err(Error::SRCH) => {
                    if let Some(rect) = comp.forget_surface(id) {
                        damage.add(rect);
                    }
                }
                Err(_) => {}
            }
        }
        // Client surfaces draw in z order among themselves (after
        // the own surfaces — see the lib docs). The headers array
        // is tiny, so a plain insertion sort is enough.
        for i in 1..n_headers {
            let mut j = i;
            while j > 0 {
                let (a, b) = (headers[j - 1], headers[j]);
                match (a, b) {
                    (Some(a), Some(b)) if a.z > b.z => {
                        headers.swap(j - 1, j);
                        j -= 1;
                    }
                    _ => break,
                }
            }
        }

        // Composite the damage (background + own surfaces +
        // pointer), draw the client surfaces over it in z order,
        // draw the panel bar over the clients, re-draw the
        // pointer on top of everything, and blit the damage.
        let Some(dirty) = damage.take() else {
            let _ = sys.yield_now();
            continue;
        };
        // A blit error here is a dropped frame, not a verdict
        // (see `blit_copied`): the first frame already proved
        // there is a display, so `-ENOSYS` cannot arrive here,
        // and `-EAGAIN` retries on the next damage.
        let _ = frame_with_clients(
            &mut sys,
            &mut comp,
            &mut *staging_bytes,
            &mut *scratch,
            dirty,
            &headers[..n_headers],
            &panel,
        );

        let _ = sys.yield_now();
    }
}

/// One frame over `damage`: build the staging [`Framebuffer`]
/// over the static buffer, composite the damage into it, draw the
/// panel bar over it, copy the damage's bytes into the scratch,
/// and blit them out. The client surfaces are drawn by the caller
/// (`frame_with_clients`) between the composite and the copy —
/// this helper is the no-clients first frame. The blit happens
/// AFTER the framebuffer borrow ends (the full-screen fallback
/// blits straight from the staging bytes, which the framebuffer
/// borrows — so the copy and the blit are two steps, not one).
/// Returns the blit result: the first frame's caller treats
/// `-ENOSYS` as "no display" (see `main`).
fn frame(
    sys: &mut Syscalls<'_>,
    comp: &mut Compositor,
    staging_bytes: &mut [u8],
    scratch: &mut [u8],
    damage: Rect,
    panel: &PanelState,
) -> Result<(), Error> {
    let n = {
        let mut fb = Framebuffer::from_bytes(&mut *staging_bytes, staging_info())
            .expect("staging framebuffer builds");
        comp.composite(&mut fb, damage);
        draw_panel(
            &mut fb,
            damage,
            panel.last_uptime_ms,
            panel.entries(),
            panel.focused_pid,
        );
        comp.redraw_pointer(&mut fb, damage);
        copy_rect_bytes(&fb, damage, &mut *scratch)
    };
    blit_copied(sys, staging_bytes, scratch, n, damage)
}

/// One frame over `damage`, with client surfaces: composite, draw
/// each client surface (re-read into the scratch, in z order),
/// draw the panel bar over the clients, re-draw the pointer on
/// top, copy the damage's bytes, then blit them out. Returns the
/// blit result (see `frame` — the loop caller ignores it: a
/// failed blit is a dropped frame, not a stuck one).
fn frame_with_clients(
    sys: &mut Syscalls<'_>,
    comp: &mut Compositor,
    staging_bytes: &mut [u8],
    scratch: &mut [u8],
    damage: Rect,
    headers: &[Option<SurfaceHeader>],
    panel: &PanelState,
) -> Result<(), Error> {
    let n = {
        let mut fb = Framebuffer::from_bytes(&mut *staging_bytes, staging_info())
            .expect("staging framebuffer builds");
        comp.composite(&mut fb, damage);
        for header in headers.iter().flatten() {
            // Re-read the surface (its pixels may have changed since
            // the probe pass noted the header — the draw uses this
            // read's own bytes, so the geometry is self-consistent).
            // A surface that vanished between the passes is skipped
            // (the next frame's probe forgets it).
            if sys.surface_read(header.id, &mut *scratch).is_err() {
                continue;
            }
            let Some(header_bytes) = scratch.get(..SURFACE_HEADER_LEN) else {
                continue;
            };
            let Ok(header_bytes) = header_bytes.try_into() else {
                continue;
            };
            let header = SurfaceHeader::from_bytes(header_bytes);
            let Some(view) =
                SurfaceView::from_header_and_bytes(&header, &scratch[SURFACE_HEADER_LEN..])
            else {
                continue;
            };
            comp.draw_client_surface(&mut fb, &view, damage);
        }
        draw_panel(
            &mut fb,
            damage,
            panel.last_uptime_ms,
            panel.entries(),
            panel.focused_pid,
        );
        comp.redraw_pointer(&mut fb, damage);
        copy_rect_bytes(&fb, damage, &mut *scratch)
    };
    blit_copied(sys, staging_bytes, scratch, n, damage)
}

/// Blit `damage` out: `n` bytes were copied into the scratch by
/// the frame (0 when the rect is too big for it), so `fb_blit`
/// those — or, when the rect is too big for the scratch (w*h*4
/// over ~256 KiB), blit the whole screen straight from the staging
/// bytes instead (the damage is repainted either way; the
/// full-screen blit is just more bytes on the wire). Returns the
/// blit result: `-ENOSYS` is "no display" (the first frame's
/// caller exits cleanly on it); `-EAGAIN` is a busy GPU lock and
/// any other error a dropped frame — the damage is re-noted next
/// frame (client surfaces re-read every frame, the pointer
/// re-marks its rect on the next move), so a failed blit is a
/// dropped frame, not a stuck one.
fn blit_copied(
    sys: &mut Syscalls<'_>,
    staging_bytes: &[u8],
    scratch: &[u8],
    n: usize,
    damage: Rect,
) -> Result<(), Error> {
    if n > 0 {
        sys.fb_blit(&scratch[..n], damage.x, damage.y, damage.w, damage.h)
    } else {
        // Too big for the scratch (or an empty rect, which the
        // caller already filtered): the whole screen, straight
        // from the staging bytes (3 MiB — the kernel's blit
        // handler bounds the copy by geometry, not by the 1 MiB
        // syscall length cap, and the staging sits in the
        // compositor's image region, so the region check passes).
        sys.fb_blit(staging_bytes, 0, 0, SCREEN_WIDTH, SCREEN_HEIGHT)
    }
}
