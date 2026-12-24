//! The RustOS userspace compositor (Desktop Phase 2): the
//! host-testable half — a surface list with z-order, damage-rect
//! tracking, and a compositor over a [`rustos_fb::Framebuffer`]
//! staging buffer (Bgr, 1024x768). The freestanding binary
//! (`src/bin/compositor.rs`) owns the staging buffer (a static BSS
//! array — the 64 KiB program heap cannot hold a 3 MiB frame) and
//! drives this logic: take over the display, composite damage into
//! the staging buffer, `fb_blit` the damaged rects.
//!
//! # How a frame is built
//!
//! [`Compositor::composite`] redraws only the damaged region:
//! background fill, then the compositor's own surfaces in z order
//! (later surfaces over earlier ones), then the mouse pointer
//! (topmost). Client surfaces arrive through the kernel relay pool
//! (syscalls 1008/1010): the compositor keeps only their geometry
//! ([`KnownSurface`]) — a 256x256 surface is 256 KiB of pixels,
//! four times the heap — and streams the pixels in per frame with
//! [`Compositor::draw_client_surface`], which reads them straight
//! out of the shared `surface_read` scratch buffer. Own surfaces
//! are solid colours ([`Surface`] holds one word, not a pixel
//! buffer — a 320x200 test rectangle would be 256 KiB of pixels,
//! four times the heap) and live in the heap as small structs.
//!
//! # Z-order
//!
//! Own test rectangles sit at the bottom (z 0, 1); client surfaces
//! draw after them, sorted by z among themselves; the pointer is
//! always topmost. Client z does NOT interleave with the own
//! rectangles in this phase (a client at z 0 still draws over the
//! own rectangles) — the own rectangles are a boot placeholder, not
//! a window layer; Phase 3 can give them real window ids.
//!
//! # Phase 3: focus + panel
//!
//! The compositor owns the pointer, so it owns click-to-focus:
//! [`Compositor::hit_test`] finds the topmost client surface under
//! a mouse button-press and the binary focuses its owner pid
//! (`focus_set`, syscall 1011). The compositor never takes
//! keyboard events — the kernel routes those to the focused pid,
//! never to the takeover pid — so the Phase 2 bug (a keystroke
//! the compositor dropped never reached the shell) is gone at the
//! routing layer, not by discipline in the poll loop.
//!
//! The top bar ([`draw_panel`], 16 px — one glyph row) is the
//! compositor's own drawing, not a client surface: an uptime
//! readout (`up HH:MM:SS`) and the running apps from `task_list`
//! (syscall 1012) as `name:pid` entries, the focused one drawn
//! inverted. It is drawn after the client surfaces and before the
//! pointer re-draw, so it stays topmost over clients and under
//! the pointer.
//!
//! # Colours
//!
//! The background is dark slate [`BACKGROUND`] (#1E2A3A). The two
//! test rectangles are brick red (#C0392B) at (80, 60, 320x200,
//! z 0) and blue (#2E86C1) at (240, 160, 320x200, z 1) — they
//! overlap, so the blue visibly covers the red where they cross.
//! The pointer is a 12x12 white square ([`POINTER_SIZE`]).

#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use rustos_fb::{FrameBufferInfo, Framebuffer, PixelFormat, Rgb};
use rustos_syscall::{SurfaceHeader, TaskInfo, SURFACE_HEADER_LEN};

/// Screen width in pixels (the virtio-gpu fallback geometry —
/// the kernel's `gpu::fallback_geometry`).
pub const SCREEN_WIDTH: u32 = 1024;
/// Screen height in pixels.
pub const SCREEN_HEIGHT: u32 = 768;

/// The top bar's height, in pixels (Desktop Phase 3): one text
/// row — the framebuffer's glyph cell is 8x16, so the bar is
/// exactly one glyph row tall.
pub const PANEL_HEIGHT: u32 = 16;
/// The top bar's background: a touch lighter than the main
/// [`BACKGROUND`], so the bar reads as a bar, still dark (see
/// the module docs — diagram panels stay dark).
pub const PANEL_BG: Rgb = Rgb::new(0x2A, 0x3A, 0x4E);
/// The top bar's text colour: white.
pub const PANEL_FG: Rgb = Rgb::WHITE;

/// The top bar's rect: the full width, [`PANEL_HEIGHT`] tall.
pub const fn panel_rect() -> Rect {
    Rect::new(0, 0, SCREEN_WIDTH, PANEL_HEIGHT)
}

/// Uptime split into (hours, minutes, seconds) for the panel
/// readout (Desktop Phase 3): hours cap at 99 (the field is two
/// digits — past 99 hours the clock reads 99:59:59, it never
/// wraps and never widens the bar).
pub const fn uptime_parts(ms: u64) -> (u32, u32, u32) {
    let secs = (ms / 1000) as u32;
    let h = secs / 3600;
    // Hours cap at 99 (the field is two digits) — `min` is not
    // const, so the cap is a plain branch.
    let h = if h > 99 { 99 } else { h };
    let m = (secs / 60) % 60;
    let s = secs % 60;
    (h, m, s)
}

/// The background colour: dark slate #1E2A3A (see the module
/// docs). Dark, so the test rectangles and the white pointer read
/// against it, and so the display never flashes white at boot.
pub const BACKGROUND: Rgb = Rgb::new(0x1E, 0x2A, 0x3A);
/// The background as one Bgr pixel word ([`pack_bgr`]).
pub const BACKGROUND_WORD: u32 = pack_bgr(BACKGROUND);

/// The mouse pointer is a solid white square this many pixels on
/// a side, drawn topmost (see the module docs).
pub const POINTER_SIZE: u32 = 12;
/// The pointer colour: white.
pub const POINTER_COLOR: Rgb = Rgb::WHITE;

/// The two test rectangles the compositor draws of its own (see
/// the module docs): (x, y, w, h, z, colour).
pub const TEST_RECT_A: (u32, u32, u32, u32, u32, Rgb) =
    (80, 60, 320, 200, 0, Rgb::new(0xC0, 0x39, 0x2B));
/// The second test rectangle: blue, overlapping the first.
pub const TEST_RECT_B: (u32, u32, u32, u32, u32, Rgb) =
    (240, 160, 320, 200, 1, Rgb::new(0x2E, 0x86, 0xC1));

/// The initial pointer position: the centre of the screen.
pub const POINTER_HOME: (u32, u32) = (SCREEN_WIDTH / 2, SCREEN_HEIGHT / 2);

/// The shared surface-read/blit scratch size: one surface header
/// plus the largest surface's pixels (256x256x4). The binary owns
/// one static buffer of this size and uses it for both jobs at
/// different times (read a surface, then blit the damage) — never
/// both at once.
pub const SCRATCH_LEN: usize =
    SURFACE_HEADER_LEN + rustos_syscall::MAX_SURFACE_W as usize * rustos_syscall::MAX_SURFACE_H as usize * 4;

/// Pack an [`Rgb`] colour into one Bgr pixel word (the
/// framebuffer's format — blue in the low byte, red in the third).
/// `const`, so the background word is a compile-time constant.
pub const fn pack_bgr(color: Rgb) -> u32 {
    (color.b as u32) | ((color.g as u32) << 8) | ((color.r as u32) << 16)
}

/// The staging framebuffer's layout: 1024x768, Bgr, 4 bytes per
/// pixel, stride == width. The binary builds its `Framebuffer`
/// over the static staging buffer with this info.
pub const fn staging_info() -> FrameBufferInfo {
    FrameBufferInfo {
        byte_len: (SCREEN_WIDTH * SCREEN_HEIGHT * 4) as usize,
        width: SCREEN_WIDTH as usize,
        height: SCREEN_HEIGHT as usize,
        pixel_format: PixelFormat::Bgr,
        bytes_per_pixel: 4,
        stride: SCREEN_WIDTH as usize,
    }
}

/// One rectangle: a position plus a size, in pixels. (x, y) is the
/// top-left corner; the rect covers [x, x+w) x [y, y+h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left edge, in pixels from the screen's left.
    pub x: u32,
    /// Top edge, in pixels from the screen's top.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

impl Rect {
    /// Build a rect.
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// The whole screen.
    pub const fn full_screen() -> Self {
        Self::new(0, 0, SCREEN_WIDTH, SCREEN_HEIGHT)
    }

    /// True when the rect covers no pixels.
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Right edge (exclusive), saturating: a rect can carry
    /// geometry straight from a client surface header (noted
    /// before the pixel-length validation runs), and a garbage
    /// header near `u32::MAX` must clip to nothing, never
    /// overflow-panic the compositor into a restart loop. This
    /// is the ONE place that guard lives — `intersect`, `union`
    /// and `KnownSurface::contains` all read edges through here.
    const fn right(self) -> u32 {
        self.x.saturating_add(self.w)
    }

    /// Bottom edge (exclusive), saturating (see [`Rect::right`]).
    const fn bottom(self) -> u32 {
        self.y.saturating_add(self.h)
    }

    /// The overlap of the two rects, or `None` when they do not
    /// overlap. Empty results are `None` too (an empty rect is
    /// never damage). Edges saturate (see [`Rect::right`]).
    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        if x2 <= x || y2 <= y {
            return None;
        }
        Some(Rect::new(x, y, x2 - x, y2 - y))
    }

    /// The smallest rect covering both rects (empty rects are
    /// ignored — the union with an empty rect is the other rect).
    pub fn union(self, other: Rect) -> Rect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        // Saturating edges (see `right`): garbage geometry
        // unions to a huge rect that then clamps to the screen,
        // instead of overflowing.
        let x2 = self.right().max(other.right());
        let y2 = self.bottom().max(other.bottom());
        Rect::new(x, y, x2 - x, y2 - y)
    }

    /// The rect clipped to the screen, or `None` when it lies
    /// wholly off-screen (or is empty). A rect hanging half off
    /// an edge clips to the visible half — it is still damage.
    pub fn clamp_to_screen(self) -> Option<Rect> {
        self.intersect(Rect::full_screen())
    }
}

/// Damage tracking: the union of the dirty rects, clamped to the
/// screen. The compositor adds a rect for everything that changed
/// (a moved pointer's old and new positions, a new or moved
/// surface, a vanished surface's old position), then composites
/// and blits the union once per frame — one blit per frame, not
/// one per change.
#[derive(Debug, Clone, Copy, Default)]
pub struct DamageTracker {
    /// The accumulated dirty rect, or `None` when nothing is dirty.
    dirty: Option<Rect>,
}

impl DamageTracker {
    /// Empty: nothing dirty.
    pub const fn new() -> Self {
        Self { dirty: None }
    }

    /// Add a rect to the damage: unioned in, clamped to the
    /// screen. Off-screen and empty rects add nothing.
    pub fn add(&mut self, rect: Rect) {
        let Some(clamped) = rect.clamp_to_screen() else {
            return;
        };
        self.dirty = Some(match self.dirty {
            None => clamped,
            Some(d) => d.union(clamped),
        });
    }

    /// The accumulated damage, if any.
    pub const fn get(&self) -> Option<Rect> {
        self.dirty
    }

    /// Take the accumulated damage, resetting to clean. The
    /// caller composites and blits the returned rect (if any),
    /// then the next frame starts clean.
    pub fn take(&mut self) -> Option<Rect> {
        self.dirty.take()
    }

    /// True when nothing is dirty.
    pub const fn is_clean(&self) -> bool {
        self.dirty.is_none()
    }
}

/// One of the compositor's OWN surfaces: a solid colour, not a
/// pixel buffer. Client surfaces are NOT stored this way (see the
/// module docs): they are streamed in per frame as
/// [`SurfaceView`]s. A solid surface used to own its pixels in
/// the heap (`Vec<u32>`, `w*h` words) — the two test rectangles
/// are 320x200, so each allocated 256 KiB, four times the 64 KiB
/// program heap, and the compositor died on its first frame with
/// "memory allocation of 256000 bytes failed". A solid surface is
/// one colour, so it stores just the colour (one word) and the
/// composite fills the rect with it — no heap at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surface {
    /// The compositor-local id (not a kernel surface id — own
    /// surfaces never go through the relay pool).
    pub id: u32,
    /// Left edge in pixels.
    pub x: u32,
    /// Top edge in pixels.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
    /// Z-order: lower draws first (under higher z).
    pub z: u32,
    /// The solid colour, as a Bgr word.
    pub color: u32,
}

impl Surface {
    /// Build a solid-colour surface (the test rectangles). No
    /// allocation: the colour is the whole surface.
    pub fn solid(id: u32, x: u32, y: u32, w: u32, h: u32, z: u32, color: Rgb) -> Self {
        Self {
            id,
            x,
            y,
            w,
            h,
            z,
            color: pack_bgr(color),
        }
    }

    /// The surface's rect.
    pub const fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.w, self.h)
    }
}

/// One CLIENT surface, borrowed: the geometry from its
/// [`SurfaceHeader`] plus the pixel bytes straight out of the
/// `surface_read` scratch buffer (Bgr, 4 bytes/pixel, row-major,
/// `w*h*4` bytes). Borrowed, not owned — the pixels are re-read
/// every frame (see the module docs), so nothing here allocates.
#[derive(Debug, Clone, Copy)]
pub struct SurfaceView<'a> {
    /// Left edge in pixels.
    pub x: u32,
    /// Top edge in pixels.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
    /// Z-order: lower draws first (under higher z).
    pub z: u32,
    /// The pixels, Bgr bytes, row-major, `w*h*4` of them.
    pub pixels: &'a [u8],
}

impl<'a> SurfaceView<'a> {
    /// Build a view from a [`SurfaceHeader`] (from the bytes a
    /// `surface_read` returned) plus the pixel bytes after the
    /// header. Returns `None` when the byte slice is shorter than
    /// the header claims — a short read is a bug, never a partial
    /// surface — and when `pixel_len` disagrees with `w*h*4`:
    /// the draw indexes pixels by geometry, so a header whose
    /// length and geometry disagree is malformed, never drawn
    /// half-way and abandoned mid-surface.
    pub fn from_header_and_bytes(header: &SurfaceHeader, bytes: &'a [u8]) -> Option<Self> {
        let geometry_len = (header.w as usize)
            .checked_mul(header.h as usize)?
            .checked_mul(4)?;
        if header.pixel_len as usize != geometry_len {
            return None;
        }
        let pixels = bytes.get(..geometry_len)?;
        Some(Self {
            x: header.x,
            y: header.y,
            w: header.w,
            h: header.h,
            z: header.z,
            pixels,
        })
    }

    /// The surface's rect.
    pub const fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.w, self.h)
    }
}

/// One client surface's geometry, as the compositor remembers it
/// between frames (see the module docs): the id, the rect, the z,
/// and the owner pid. No pixels — they are streamed in per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownSurface {
    /// The kernel surface id (from the relay pool).
    pub id: u32,
    /// Left edge in pixels.
    pub x: u32,
    /// Top edge in pixels.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
    /// Z-order.
    pub z: u32,
    /// The submitting task's pid (Desktop Phase 3 — the
    /// click-to-focus target: a click on this surface focuses
    /// this pid).
    pub owner: u32,
}

impl KnownSurface {
    /// Build from a [`SurfaceHeader`].
    pub const fn from_header(header: &SurfaceHeader) -> Self {
        Self {
            id: header.id,
            x: header.x,
            y: header.y,
            w: header.w,
            h: header.h,
            z: header.z,
            owner: header.owner,
        }
    }

    /// The surface's rect.
    pub const fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.w, self.h)
    }

    /// True when the point (`px`, `py`) lies inside this surface.
    /// Edges saturate (see [`Rect::right`]): hit-testing a
    /// garbage-geometry surface answers, never panics.
    pub const fn contains(&self, px: u32, py: u32) -> bool {
        let rect = self.rect();
        px >= self.x && px < rect.right() && py >= self.y && py < rect.bottom()
    }
}

/// The compositor's state: its own surfaces (z-sorted), the client
/// surfaces it knows about (geometry only), and the pointer
/// position. The staging framebuffer is NOT held here — the caller
/// (the binary) owns it and passes it to [`composite`](Self::composite)
/// and [`draw_client_surface`](Self::draw_client_surface) each
/// frame, so the binary can blit straight from the staging bytes
/// between frames without fighting a borrow.
#[derive(Debug, Default)]
pub struct Compositor {
    /// Own surfaces, kept sorted by z (ascending — later draws
    /// over earlier; the sort is stable, so equal z keeps
    /// insertion order and a later surface covers an earlier one).
    surfaces: Vec<Surface>,
    /// Client surfaces, by kernel id.
    known: Vec<KnownSurface>,
    /// The pointer's top-left corner, in pixels.
    pointer: (u32, u32),
}

impl Compositor {
    /// Empty: no surfaces, the pointer at the screen centre.
    pub fn new() -> Self {
        Self {
            surfaces: Vec::new(),
            known: Vec::new(),
            pointer: POINTER_HOME,
        }
    }

    /// Add an own surface (a test rectangle), keeping z order.
    /// Returns the surface's rect (the caller marks it damaged).
    pub fn add_surface(&mut self, surface: Surface) -> Rect {
        let rect = surface.rect();
        self.surfaces.push(surface);
        self.surfaces.sort_by_key(|s| s.z);
        rect
    }

    /// Remove an own surface by id. Returns its old rect (the
    /// caller marks it damaged) or `None` when there is no such
    /// surface.
    pub fn remove_surface(&mut self, id: u32) -> Option<Rect> {
        let pos = self.surfaces.iter().position(|s| s.id == id)?;
        Some(self.surfaces.remove(pos).rect())
    }

    /// The own surfaces, in draw order (z ascending).
    pub fn surfaces(&self) -> &[Surface] {
        &self.surfaces
    }

    /// The client surfaces the compositor knows about.
    pub fn known_surfaces(&self) -> &[KnownSurface] {
        &self.known
    }

    /// The pointer's top-left corner.
    pub const fn pointer(&self) -> (u32, u32) {
        self.pointer
    }

    /// The pointer's rect (a [`POINTER_SIZE`] square).
    pub const fn pointer_rect(&self) -> Rect {
        Rect::new(self.pointer.0, self.pointer.1, POINTER_SIZE, POINTER_SIZE)
    }

    /// Move the pointer by (`dx`, `dy`) pixels, clamped so the
    /// whole square stays on screen. Returns the damage: the union
    /// of the old and new pointer rects (both must be repainted —
    /// the old position back to whatever was under it, the new one
    /// with the pointer on top). A zero move returns an empty
    /// damage rect (nothing changed).
    pub fn move_pointer(&mut self, dx: i32, dy: i32) -> Rect {
        let old = self.pointer_rect();
        if dx == 0 && dy == 0 {
            return Rect::new(old.x, old.y, 0, 0);
        }
        let max_x = (SCREEN_WIDTH - POINTER_SIZE) as i32;
        let max_y = (SCREEN_HEIGHT - POINTER_SIZE) as i32;
        // Saturating: a frame's accumulated motion is untrusted
        // input sums — an extreme delta clamps to the edge,
        // never overflows.
        let nx = (self.pointer.0 as i32).saturating_add(dx).clamp(0, max_x) as u32;
        let ny = (self.pointer.1 as i32).saturating_add(dy).clamp(0, max_y) as u32;
        self.pointer = (nx, ny);
        old.union(self.pointer_rect())
    }

    /// Note a client surface from its [`SurfaceHeader`] (after a
    /// `surface_read`): record it if new, update the geometry if
    /// it moved or resized. Returns the damage — the surface's
    /// rect (new surfaces and updates alike: the pixels may have
    /// changed even when the geometry did not, so the rect is
    /// always repainted), unioned with the old rect when the
    /// surface moved (the old position must be repainted too).
    pub fn note_surface(&mut self, header: &SurfaceHeader) -> Rect {
        let new = KnownSurface::from_header(header);
        match self.known.iter_mut().find(|k| k.id == new.id) {
            Some(known) => {
                let old_rect = known.rect();
                *known = new;
                old_rect.union(new.rect())
            }
            None => {
                self.known.push(new);
                new.rect()
            }
        }
    }

    /// Forget a client surface (it vanished from the pool — the
    /// probe said `-ESRCH`). Returns its old rect (the caller
    /// marks it damaged) or `None` when it was not known.
    pub fn forget_surface(&mut self, id: u32) -> Option<Rect> {
        let pos = self.known.iter().position(|k| k.id == id)?;
        Some(self.known.remove(pos).rect())
    }

    /// Click-to-focus hit test (Desktop Phase 3): the owner pid
    /// of the topmost client surface containing the point
    /// (`px`, `py`), or `None` when no client surface covers it.
    /// Topmost is the highest z; among equal z the later-noted
    /// surface wins (the draw pass's stable z order draws it
    /// last). The compositor's own test rectangles are NOT
    /// hit-tested — they have no owner, so a click on one
    /// focuses nothing. The caller turns the pid into a
    /// `focus_set` call.
    pub fn hit_test(&self, px: u32, py: u32) -> Option<u32> {
        let mut best: Option<&KnownSurface> = None;
        for surface in &self.known {
            if !surface.contains(px, py) {
                continue;
            }
            let take = match best {
                None => true,
                Some(b) => surface.z >= b.z,
            };
            if take {
                best = Some(surface);
            }
        }
        best.map(|s| s.owner)
    }

    /// Composite the damaged region into the staging framebuffer:
    /// background fill over the damage, then the own surfaces in
    /// z order (clipped to the damage), then the pointer on top
    /// (clipped to the damage). Client surfaces are NOT drawn here
    /// — the caller draws them after this, in z order, with
    /// [`draw_client_surface`](Self::draw_client_surface), because
    /// their pixels arrive one surface at a time from the relay
    /// pool. An empty or off-screen damage rect draws nothing.
    pub fn composite(&self, fb: &mut Framebuffer, dirty: Rect) {
        let Some(dirty) = dirty.clamp_to_screen() else {
            return;
        };
        fill_rect(fb, dirty, BACKGROUND);
        for surface in &self.surfaces {
            let Some(area) = surface.rect().intersect(dirty) else {
                continue;
            };
            draw_words(fb, surface, area);
        }
        if let Some(area) = self.pointer_rect().intersect(dirty) {
            fill_rect(fb, area, POINTER_COLOR);
        }
    }

    /// Draw one client surface into the staging framebuffer,
    /// clipped to the damage rect (and to the screen): the pixels
    /// are Bgr bytes, decoded per pixel. Drawn AFTER
    /// [`composite`](Self::composite) (over the own surfaces and
    /// the background), in z order among client surfaces — the
    /// caller sorts the views by z before calling this for each.
    /// The pointer is NOT redrawn here: it is drawn by
    /// `composite` before the client surfaces, so a client surface
    /// under the pointer would cover it — the caller re-draws the
    /// pointer after the last client surface (see
    /// [`redraw_pointer`](Self::redraw_pointer)).
    pub fn draw_client_surface(&self, fb: &mut Framebuffer, view: &SurfaceView, dirty: Rect) {
        let Some(dirty) = dirty.clamp_to_screen() else {
            return;
        };
        let Some(area) = view.rect().intersect(dirty) else {
            return;
        };
        for row in 0..area.h {
            let sy = area.y + row - view.y;
            let sx = area.x - view.x;
            for col in 0..area.w {
                let idx = ((sy * view.w) + (sx + col)) as usize * 4;
                let Some(px) = view.pixels.get(idx..idx + 4) else {
                    return;
                };
                let word = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                fb.set_pixel(
                    (area.x + col) as usize,
                    (area.y + row) as usize,
                    fb.unpack(word),
                );
            }
        }
    }

    /// Re-draw the pointer over the staging framebuffer, clipped
    /// to the damage rect: call after the last client surface, so
    /// the pointer stays topmost (client surfaces draw over the
    /// `composite` pass that painted it).
    pub fn redraw_pointer(&self, fb: &mut Framebuffer, dirty: Rect) {
        let Some(dirty) = dirty.clamp_to_screen() else {
            return;
        };
        if let Some(area) = self.pointer_rect().intersect(dirty) {
            fill_rect(fb, area, POINTER_COLOR);
        }
    }
}

/// Draw the top bar (Desktop Phase 3): the uptime readout and
/// the running-app list, into the staging framebuffer. One text
/// row (`up HH:MM:SS`, then one `name:pid` entry per app, two
/// spaces between entries); the focused app draws inverted (its
/// cells' background is white, its strokes the bar colour) so
/// the focused one reads at a glance. Text stops at the screen's
/// edge (128 glyph cells) — extra apps are cut, never wrapped,
/// never out of bounds.
///
/// The caller marks the whole bar damaged when the content
/// changes (the uptime second ticks, the app list changes, the
/// focus changes) and calls this only when `dirty` intersects
/// the bar; this function then repaints the bar in full (fill +
/// all text), so a shrunk app list leaves no stale glyphs. The
/// pointer is drawn AFTER this (the caller re-draws it last), so
/// the pointer stays topmost over the bar.
pub fn draw_panel(
    fb: &mut Framebuffer,
    dirty: Rect,
    uptime_ms: u64,
    apps: &[TaskInfo],
    focused_pid: Option<u32>,
) {
    let Some(bar) = panel_rect().intersect(dirty) else {
        return;
    };
    fill_rect(fb, bar, PANEL_BG);
    let mut col = 0usize;
    // "up HH:MM:SS" — 11 cells, then two spaces.
    let (h, m, s) = uptime_parts(uptime_ms);
    let mut text = [b' '; 11];
    text[0] = b'u';
    text[1] = b'p';
    text[3] = b'0' + (h / 10) as u8;
    text[4] = b'0' + (h % 10) as u8;
    text[5] = b':';
    text[6] = b'0' + (m / 10) as u8;
    text[7] = b'0' + (m % 10) as u8;
    text[8] = b':';
    text[9] = b'0' + (s / 10) as u8;
    text[10] = b'0' + (s % 10) as u8;
    col = draw_text(fb, col, &text, PANEL_FG, PANEL_BG);
    col = draw_text(fb, col, b"  ", PANEL_FG, PANEL_BG);
    // One "name:pid" entry per app, two spaces between entries.
    for app in apps {
        let focused = focused_pid == Some(app.pid as u32);
        let (fg, bg) = if focused {
            (PANEL_BG, PANEL_FG)
        } else {
            (PANEL_FG, PANEL_BG)
        };
        let name = app.name_str();
        col = draw_text(fb, col, name.as_bytes(), fg, bg);
        col = draw_text(fb, col, b":", fg, bg);
        let mut digits = [0u8; 20];
        let n = format_u64(app.pid, &mut digits);
        col = draw_text(fb, col, &digits[..n], fg, bg);
        col = draw_text(fb, col, b"  ", PANEL_FG, PANEL_BG);
        if col >= fb.cols() {
            break;
        }
    }
}

/// Draw `text` as glyph cells starting at `col` (row 0 — the
/// panel row), stopping at the screen's edge. Returns the next
/// free column. A non-printable byte draws the font's solid
/// block, like every other glyph cell.
fn draw_text(fb: &mut Framebuffer, mut col: usize, text: &[u8], fg: Rgb, bg: Rgb) -> usize {
    let max = fb.cols();
    for &b in text {
        if col >= max {
            break;
        }
        fb.draw_glyph(col, 0, b, fg, bg);
        col += 1;
    }
    col
}

/// Format `n` decimally into `buf` (which must hold 20 digits);
/// returns the digit count. No `alloc::format!` — the panel
/// renders into a fixed scratch, and the pid is at most a few
/// digits.
fn format_u64(mut n: u64, buf: &mut [u8; 20]) -> usize {
    // Digits land right-to-left, then the slice is reversed in
    // place — the caller takes `&buf[..n_digits]`, so the digits
    // must start at index 0.
    let mut tmp = [0u8; 20];
    let mut len = 0usize;
    if n == 0 {
        tmp[0] = b'0';
        len = 1;
    } else {
        while n > 0 {
            tmp[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
    }
    for i in 0..len {
        buf[i] = tmp[len - 1 - i];
    }
    len
}

/// Copy one rect of the staging framebuffer out as Bgr bytes, for
/// `fb_blit`: `w*h*4` bytes into `out`, row-major. Returns the
/// bytes written, or 0 when `out` is too short (the caller blits
/// the whole screen instead — a too-small scratch is a caller
/// choice, never a partial blit) or the rect is empty /
/// off-screen. The rect is clipped to the screen first.
pub fn copy_rect_bytes(fb: &Framebuffer, rect: Rect, out: &mut [u8]) -> usize {
    let Some(rect) = rect.clamp_to_screen() else {
        return 0;
    };
    let need = (rect.w * rect.h * 4) as usize;
    if out.len() < need {
        return 0;
    }
    for row in 0..rect.h {
        for col in 0..rect.w {
            let Some(rgb) = fb.pixel((rect.x + col) as usize, (rect.y + row) as usize) else {
                return 0;
            };
            let off = ((row * rect.w) + col) as usize * 4;
            out[off..off + 4].copy_from_slice(&fb.pack(rgb).to_le_bytes());
        }
    }
    need
}

/// Fill a rect of the framebuffer with one colour (clipped to the
/// screen by the caller — the rect passed in is already the
/// intersection with the damage, hence on-screen).
fn fill_rect(fb: &mut Framebuffer, rect: Rect, color: Rgb) {
    for row in 0..rect.h {
        for col in 0..rect.w {
            fb.set_pixel((rect.x + col) as usize, (rect.y + row) as usize, color);
        }
    }
}

/// Draw an own surface over `area` (already the intersection of
/// the surface's rect with the damage): a solid surface is one
/// colour, so the whole area fills with it — no per-pixel buffer
/// to read (see [`Surface`]).
fn draw_words(fb: &mut Framebuffer, surface: &Surface, area: Rect) {
    fill_rect(fb, area, fb.unpack(surface.color));
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// A fake framebuffer for the tests: a `width` x `height` Bgr
    /// buffer, exactly the shape the compositor composites into.
    /// The tests assert exact pixels against it (the task's "fake
    /// framebuffer") — `pixel` reads back what `composite` wrote.
    fn fake_fb(width: usize, height: usize) -> (Framebuffer, Vec<u32>) {
        let backing = vec![0u32; width * height];
        let info = FrameBufferInfo {
            byte_len: width * height * 4,
            width,
            height,
            pixel_format: PixelFormat::Bgr,
            bytes_per_pixel: 4,
            stride: width,
        };
        // SAFETY: `backing` outlives the framebuffer (it is
        // returned alongside it), and the byte slice covers exactly
        // its words.
        let bytes = unsafe {
            core::slice::from_raw_parts_mut(
                backing.as_ptr() as *mut u8,
                backing.len() * 4,
            )
        };
        let fb = Framebuffer::from_bytes(bytes, info).expect("fake framebuffer builds");
        (fb, backing)
    }

    /// Read one pixel back as an [`Rgb`].
    fn px(fb: &Framebuffer, x: usize, y: usize) -> Rgb {
        fb.pixel(x, y).expect("on-screen pixel")
    }

    #[test]
    fn rect_intersect_and_union_are_exact() {
        let a = Rect::new(10, 10, 20, 20);
        let b = Rect::new(25, 25, 20, 20);
        assert_eq!(a.intersect(b), Some(Rect::new(25, 25, 5, 5)));
        assert_eq!(b.intersect(a), Some(Rect::new(25, 25, 5, 5)));
        assert_eq!(a.union(b), Rect::new(10, 10, 35, 35));
        // Touching edges do not overlap; disjoint rects do not
        // intersect.
        let c = Rect::new(30, 10, 5, 5);
        assert_eq!(a.intersect(c), None);
        assert_eq!(a.intersect(Rect::new(100, 100, 5, 5)), None);
        // Empty rects intersect nothing and union to the other.
        let empty = Rect::new(10, 10, 0, 5);
        assert_eq!(a.intersect(empty), None);
        assert_eq!(a.union(empty), a);
        assert_eq!(empty.union(a), a);
    }

    #[test]
    fn rect_clamps_to_the_screen() {
        assert_eq!(
            Rect::new(0, 0, SCREEN_WIDTH, SCREEN_HEIGHT).clamp_to_screen(),
            Some(Rect::full_screen())
        );
        // Hanging half off the right edge clips to the visible half.
        assert_eq!(
            Rect::new(1000, 100, 100, 50).clamp_to_screen(),
            Some(Rect::new(1000, 100, 24, 50))
        );
        // Wholly off-screen is None; empty is None.
        assert_eq!(Rect::new(2000, 0, 10, 10).clamp_to_screen(), None);
        assert_eq!(Rect::new(0, 0, 0, 10).clamp_to_screen(), None);
    }

    #[test]
    fn damage_tracker_unions_and_clamps() {
        let mut d = DamageTracker::new();
        assert!(d.is_clean());
        d.add(Rect::new(10, 10, 20, 20));
        d.add(Rect::new(25, 25, 20, 20));
        assert_eq!(d.get(), Some(Rect::new(10, 10, 35, 35)));
        // Off-screen adds nothing; the union stays.
        d.add(Rect::new(5000, 5000, 10, 10));
        assert_eq!(d.get(), Some(Rect::new(10, 10, 35, 35)));
        // Take resets to clean.
        assert_eq!(d.take(), Some(Rect::new(10, 10, 35, 35)));
        assert!(d.is_clean());
        assert_eq!(d.take(), None);
    }

    #[test]
    fn extreme_geometry_clips_instead_of_overflowing() {
        // A garbage surface header (noted before pixel-length
        // validation) can carry geometry near u32::MAX. Every
        // rect operation on it must answer, never overflow-panic
        // the compositor into init's restart cap.
        let garbage = Rect::new(u32::MAX - 10, u32::MAX - 10, 100, 100);
        assert_eq!(garbage.clamp_to_screen(), None);
        assert_eq!(garbage.intersect(Rect::full_screen()), None);
        // A huge rect from the origin covers the whole screen.
        let huge = Rect::new(0, 0, u32::MAX, u32::MAX);
        assert_eq!(huge.clamp_to_screen(), Some(Rect::full_screen()));
        assert_eq!(huge.union(Rect::new(10, 10, 5, 5)), huge);
        // Union with garbage stays exact at the saturated edge.
        let u = Rect::new(0, 0, 10, 10).union(garbage);
        assert_eq!(u, Rect::new(0, 0, u32::MAX, u32::MAX));
        // Damage from garbage adds nothing; real damage survives.
        let mut d = DamageTracker::new();
        d.add(garbage);
        assert!(d.is_clean());
        d.add(Rect::new(10, 10, 20, 20));
        d.add(garbage);
        assert_eq!(d.get(), Some(Rect::new(10, 10, 20, 20)));
        // Hit-testing garbage geometry answers without panicking,
        // and the pointer never lands inside it.
        let mut comp = Compositor::new();
        let header = SurfaceHeader {
            id: 1,
            owner: 7,
            x: u32::MAX - 10,
            y: u32::MAX - 10,
            w: 100,
            h: 100,
            z: 0,
            pixel_len: 40_000,
        };
        comp.note_surface(&header);
        assert_eq!(comp.hit_test(512, 384), None);
        // Extreme pointer motion clamps to the screen edge.
        comp.move_pointer(i32::MAX, i32::MIN);
        assert_eq!(comp.pointer(), (SCREEN_WIDTH - POINTER_SIZE, 0));
        comp.move_pointer(i32::MIN, i32::MAX);
        assert_eq!(comp.pointer(), (0, SCREEN_HEIGHT - POINTER_SIZE));
    }

    #[test]
    fn pack_bgr_matches_the_framebuffer_round_trip() {
        // The compositor packs colours as Bgr words; the
        // framebuffer unpacks them back to the same Rgb — the
        // draw path's exactness rests on this.
        let (fb, _backing) = fake_fb(16, 16);
        for color in [
            Rgb::new(0xC0, 0x39, 0x2B),
            Rgb::new(0x2E, 0x86, 0xC1),
            Rgb::new(0x1E, 0x2A, 0x3A),
            Rgb::WHITE,
            Rgb::BLACK,
        ] {
            assert_eq!(fb.unpack(pack_bgr(color)), color);
        }
        assert_eq!(BACKGROUND_WORD, pack_bgr(BACKGROUND));
    }

    #[test]
    fn composite_paints_background_and_test_rectangles_exactly() {
        // The first frame: full-screen damage — background
        // everywhere, the red rect over it, the blue rect over
        // the red where they overlap, the pointer on top.
        let (mut fb, _backing) = fake_fb(SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize);
        let mut comp = Compositor::new();
        let (ax, ay, aw, ah, az, ac) = TEST_RECT_A;
        let (bx, by, bw, bh, bz, bc) = TEST_RECT_B;
        comp.add_surface(Surface::solid(0, ax, ay, aw, ah, az, ac));
        comp.add_surface(Surface::solid(1, bx, by, bw, bh, bz, bc));
        comp.composite(&mut fb, Rect::full_screen());
        // Background where nothing covers it.
        assert_eq!(px(&fb, 0, 0), BACKGROUND);
        assert_eq!(px(&fb, 1023, 767), BACKGROUND);
        // Inside the red rect only: red.
        assert_eq!(px(&fb, 100, 100), ac);
        assert_eq!(px(&fb, 150, 100), ac);
        // Inside the overlap: blue covers red.
        assert_eq!(px(&fb, 300, 200), bc);
        assert_eq!(px(&fb, 399, 259), bc);
        assert_eq!(px(&fb, 400, 250), bc);
        // Inside the blue rect only: blue.
        assert_eq!(px(&fb, 500, 300), bc);
        // Just outside both rects: background again.
        assert_eq!(px(&fb, 79, 59), BACKGROUND);
        assert_eq!(px(&fb, 561, 361), BACKGROUND);
        // The pointer at the centre: white, topmost.
        assert_eq!(px(&fb, 512, 384), POINTER_COLOR);
        assert_eq!(px(&fb, 523, 395), POINTER_COLOR);
        assert_eq!(px(&fb, 524, 384), BACKGROUND);
    }

    #[test]
    fn solid_surface_is_one_word_not_a_pixel_buffer() {
        // Fix round 9, item 4: a solid surface used to own its
        // pixels in the heap (`Vec<u32>`, `w*h` words) — the two
        // 320x200 test rectangles each allocated 256 KiB, four
        // times the 64 KiB program heap, and the compositor died
        // on its first frame with "memory allocation of 256000
        // bytes failed". A solid surface is one colour, so the
        // struct is the geometry plus one word — small enough
        // that constructing it allocates nothing at all.
        assert_eq!(core::mem::size_of::<Surface>(), 28);
        let s = Surface::solid(0, 80, 60, 320, 200, 0, Rgb::new(0xC0, 0x39, 0x2B));
        assert_eq!(s.color, pack_bgr(Rgb::new(0xC0, 0x39, 0x2B)));
        // ...and it still paints: a full-screen 1024x768 solid
        // surface (3 MiB of pixels under the old layout)
        // composites exactly, with no heap behind it.
        let (mut fb, _backing) = fake_fb(SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize);
        let mut comp = Compositor::new();
        comp.add_surface(Surface::solid(
            9,
            0,
            0,
            SCREEN_WIDTH,
            SCREEN_HEIGHT,
            0,
            Rgb::new(1, 2, 3),
        ));
        comp.composite(&mut fb, Rect::full_screen());
        // The pointer is topmost at the centre, so check the
        // corners instead.
        assert_eq!(px(&fb, 0, 0), Rgb::new(1, 2, 3));
        assert_eq!(px(&fb, 1023, 767), Rgb::new(1, 2, 3));
        assert_eq!(px(&fb, 512, 384), POINTER_COLOR);
    }

    #[test]
    fn composite_redraws_only_the_damaged_region() {
        // A small damage rect repaints only that rect: pixels
        // outside it keep whatever they had (here, a stale
        // marker colour the composite must not touch).
        let (mut fb, _backing) = fake_fb(64, 48);
        let mut comp = Compositor::new();
        comp.add_surface(Surface::solid(0, 10, 10, 20, 20, 0, Rgb::new(0xC0, 0x39, 0x2B)));
        // Paint a marker outside the damage by hand, then
        // composite a rect that does not cover it.
        fb.set_pixel(60, 40, Rgb::new(1, 2, 3));
        comp.composite(&mut fb, Rect::new(10, 10, 20, 20));
        assert_eq!(px(&fb, 15, 15), Rgb::new(0xC0, 0x39, 0x2B));
        assert_eq!(px(&fb, 60, 40), Rgb::new(1, 2, 3), "untouched");
        // And the background inside a damage rect but outside the
        // surface is repainted (here (5,5), damaged on its own).
        assert_eq!(px(&fb, 5, 5), Rgb::new(0, 0, 0), "not yet damaged");
        fb.set_pixel(5, 5, Rgb::new(9, 9, 9));
        comp.composite(&mut fb, Rect::new(0, 0, 10, 10));
        assert_eq!(px(&fb, 5, 5), BACKGROUND);
        assert_eq!(px(&fb, 60, 40), Rgb::new(1, 2, 3), "still untouched");
    }

    #[test]
    fn z_order_later_surfaces_cover_earlier_ones() {
        let (mut fb, _backing) = fake_fb(64, 48);
        let mut comp = Compositor::new();
        // Added out of z order: the z-1 surface must still draw
        // over the z-0 one, and the z-2 surface (added last) must
        // draw over both.
        comp.add_surface(Surface::solid(0, 10, 10, 20, 20, 1, Rgb::new(0, 0, 255)));
        comp.add_surface(Surface::solid(1, 10, 10, 20, 20, 0, Rgb::new(255, 0, 0)));
        comp.add_surface(Surface::solid(2, 15, 15, 10, 10, 2, Rgb::new(0, 255, 0)));
        comp.composite(&mut fb, Rect::full_screen());
        // The z-1 blue covers the z-0 red; the z-2 green covers
        // both where it sits.
        assert_eq!(px(&fb, 12, 12), Rgb::new(0, 0, 255));
        assert_eq!(px(&fb, 17, 17), Rgb::new(0, 255, 0));
        assert_eq!(px(&fb, 28, 28), Rgb::new(0, 0, 255));
    }

    #[test]
    fn pointer_moves_and_stays_on_screen() {
        let mut comp = Compositor::new();
        assert_eq!(comp.pointer(), POINTER_HOME);
        // A small move: the damage is the union of old and new.
        let damage = comp.move_pointer(10, -5);
        assert_eq!(comp.pointer(), (522, 379));
        assert_eq!(damage, Rect::new(512, 379, 22, 17));
        // A huge move clamps to the screen's edge (the whole
        // square stays visible).
        comp.move_pointer(10000, 10000);
        assert_eq!(
            comp.pointer(),
            (SCREEN_WIDTH - POINTER_SIZE, SCREEN_HEIGHT - POINTER_SIZE)
        );
        comp.move_pointer(-10000, -10000);
        assert_eq!(comp.pointer(), (0, 0));
        // A zero move damages nothing.
        let damage = comp.move_pointer(0, 0);
        assert!(damage.is_empty());
    }

    #[test]
    fn pointer_is_topmost_over_surfaces() {
        // The pointer starts at the centre; put a surface under
        // it and composite — the pointer's white wins.
        let (mut fb, _backing) = fake_fb(SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize);
        let mut comp = Compositor::new();
        comp.add_surface(Surface::solid(0, 500, 370, 100, 100, 0, Rgb::new(255, 0, 0)));
        comp.composite(&mut fb, Rect::full_screen());
        assert_eq!(px(&fb, 515, 390), POINTER_COLOR);
        assert_eq!(px(&fb, 550, 400), Rgb::new(255, 0, 0));
    }

    #[test]
    fn client_surface_draws_over_own_surfaces_in_z_order() {
        // Two client surfaces (streamed views, not owned): the
        // higher z covers the lower where they overlap, and both
        // cover the own test rectangle.
        let (mut fb, _backing) = fake_fb(64, 48);
        let mut comp = Compositor::new();
        comp.add_surface(Surface::solid(0, 10, 10, 30, 30, 0, Rgb::new(255, 0, 0)));
        comp.composite(&mut fb, Rect::full_screen());
        let green = [0u8; 10 * 10 * 4]
            .iter()
            .enumerate()
            .map(|(i, _)| [0u8, 255, 0, 0][i % 4])
            .collect::<Vec<u8>>();
        let yellow = [0u8; 10 * 10 * 4]
            .iter()
            .enumerate()
            .map(|(i, _)| [0u8, 255, 255, 0][i % 4])
            .collect::<Vec<u8>>();
        let low = SurfaceView {
            x: 15,
            y: 15,
            w: 10,
            h: 10,
            z: 0,
            pixels: &green,
        };
        let high = SurfaceView {
            x: 20,
            y: 20,
            w: 10,
            h: 10,
            z: 5,
            pixels: &yellow,
        };
        comp.draw_client_surface(&mut fb, &low, Rect::full_screen());
        comp.draw_client_surface(&mut fb, &high, Rect::full_screen());
        // Green where only the low surface covers; yellow where
        // the high one covers (including over the green).
        assert_eq!(px(&fb, 17, 17), Rgb::new(0, 255, 0));
        assert_eq!(px(&fb, 22, 22), Rgb::new(255, 255, 0));
        // The own red rect still shows where no client covers it.
        assert_eq!(px(&fb, 12, 12), Rgb::new(255, 0, 0));
        // A draw clipped to a damage rect leaves the rest alone.
        comp.draw_client_surface(&mut fb, &low, Rect::new(15, 15, 5, 5));
        assert_eq!(px(&fb, 17, 17), Rgb::new(0, 255, 0));
        assert_eq!(px(&fb, 22, 22), Rgb::new(255, 255, 0), "outside the damage");
    }

    #[test]
    fn surface_view_rejects_a_short_read() {
        let header = SurfaceHeader::new(1, 0, 0, 2, 2, 0, 4);
        assert!(SurfaceView::from_header_and_bytes(&header, &[0u8; 16]).is_some());
        assert!(SurfaceView::from_header_and_bytes(&header, &[0u8; 15]).is_none());
        let view = SurfaceView::from_header_and_bytes(&header, &[0u8; 16]).unwrap();
        assert_eq!((view.x, view.y, view.w, view.h, view.z), (0, 0, 2, 2, 0));
    }

    #[test]
    fn surface_view_rejects_pixel_len_geometry_mismatch() {
        // pixel_len shorter than w*h*4: enough bytes in the slice,
        // but the header disagrees with itself — reject, never
        // draw a partial surface and abandon it mid-row.
        let mut header = SurfaceHeader::new(1, 0, 0, 2, 2, 0, 4);
        header.pixel_len = 8;
        assert!(SurfaceView::from_header_and_bytes(&header, &[0u8; 16]).is_none());
        // pixel_len longer than w*h*4 is equally malformed.
        header.pixel_len = 64;
        assert!(SurfaceView::from_header_and_bytes(&header, &[0u8; 64]).is_none());
    }

    #[test]
    fn known_surfaces_track_geometry_and_damage() {
        let mut comp = Compositor::new();
        // New surface: damage is its rect.
        let h1 = SurfaceHeader::new(1, 100, 100, 50, 40, 3, 4);
        assert_eq!(comp.note_surface(&h1), Rect::new(100, 100, 50, 40));
        assert_eq!(comp.known_surfaces().len(), 1);
        // Same geometry again: still damage (the pixels may have
        // changed), same rect.
        assert_eq!(comp.note_surface(&h1), Rect::new(100, 100, 50, 40));
        // Moved: damage is the union of old and new.
        let h2 = SurfaceHeader::new(1, 120, 100, 50, 40, 3, 4);
        assert_eq!(comp.note_surface(&h2), Rect::new(100, 100, 70, 40));
        assert_eq!(comp.known_surfaces().len(), 1, "still one surface");
        // Forget: damage is the old rect; forgetting again is None.
        assert_eq!(comp.forget_surface(1), Some(Rect::new(120, 100, 50, 40)));
        assert_eq!(comp.forget_surface(1), None);
        assert!(comp.known_surfaces().is_empty());
    }

    #[test]
    fn copy_rect_bytes_round_trips_exact_pixels() {
        // The blit path out of the staging buffer: a 2x2 rect's
        // bytes are the framebuffer's words, little-endian.
        let (mut fb, _backing) = fake_fb(16, 16);
        fb.set_pixel(2, 3, Rgb::new(0x11, 0x22, 0x33));
        fb.set_pixel(3, 3, Rgb::new(0x44, 0x55, 0x66));
        fb.set_pixel(2, 4, Rgb::new(0x77, 0x88, 0x99));
        fb.set_pixel(3, 4, Rgb::new(0xAA, 0xBB, 0xCC));
        let mut out = [0u8; 16];
        assert_eq!(copy_rect_bytes(&fb, Rect::new(2, 3, 2, 2), &mut out), 16);
        // Bgr words: Rgb(0x11,0x22,0x33) packs as 0x112233 (blue
        // in the low byte), so the little-endian bytes are
        // 0x33, 0x22, 0x11, 0x00 — the blit wire order.
        assert_eq!(
            out,
            [0x33, 0x22, 0x11, 0x00, 0x66, 0x55, 0x44, 0x00,
             0x99, 0x88, 0x77, 0x00, 0xCC, 0xBB, 0xAA, 0x00]
        );
        // A too-small buffer copies nothing (never a partial blit).
        let mut small = [0u8; 8];
        assert_eq!(copy_rect_bytes(&fb, Rect::new(2, 3, 2, 2), &mut small), 0);
        // An off-screen rect copies nothing.
        assert_eq!(copy_rect_bytes(&fb, Rect::new(100, 100, 2, 2), &mut out), 0);
    }

    #[test]
    fn remove_surface_returns_its_rect_for_damage() {
        let mut comp = Compositor::new();
        comp.add_surface(Surface::solid(7, 10, 10, 20, 20, 0, Rgb::new(255, 0, 0)));
        assert_eq!(comp.remove_surface(7), Some(Rect::new(10, 10, 20, 20)));
        assert_eq!(comp.remove_surface(7), None);
        assert!(comp.surfaces().is_empty());
    }

    #[test]
    fn staging_info_is_1024x768_bgr() {
        let info = staging_info();
        assert_eq!((info.width, info.height), (1024, 768));
        assert_eq!(info.pixel_format, PixelFormat::Bgr);
        assert_eq!(info.bytes_per_pixel, 4);
        assert_eq!(info.stride, 1024);
        assert_eq!(info.byte_len, 1024 * 768 * 4);
        assert_eq!(SCRATCH_LEN, SURFACE_HEADER_LEN + 256 * 256 * 4);
    }

    #[test]
    fn known_surfaces_carry_the_owner_pid() {
        // Desktop Phase 3: the header's owner (the submitting
        // pid) is what a click focuses — it must survive the
        // note/remember round trip, not just the geometry.
        let mut comp = Compositor::new();
        let h = SurfaceHeader::new(1, 100, 100, 50, 40, 3, 4);
        comp.note_surface(&h);
        let known = comp.known_surfaces();
        assert_eq!(known.len(), 1);
        assert_eq!(known[0].owner, 4);
        assert_eq!(known[0].id, 1);
        // An update keeps the owner (same task re-submitting).
        let h2 = SurfaceHeader::new(1, 120, 100, 50, 40, 3, 4);
        comp.note_surface(&h2);
        assert_eq!(comp.known_surfaces()[0].owner, 4);
    }

    #[test]
    fn hit_test_picks_the_topmost_surface_owner() {
        // Desktop Phase 3: a click focuses the owner of the
        // topmost surface under the pointer — highest z wins,
        // and a click on empty background focuses nothing (the
        // own test rectangles are not hit-tested: they have no
        // owner).
        let mut comp = Compositor::new();
        comp.note_surface(&SurfaceHeader::new(1, 100, 100, 50, 40, 0, 4));
        comp.note_surface(&SurfaceHeader::new(2, 120, 120, 50, 40, 5, 5));
        // Inside the low surface only: its owner.
        assert_eq!(comp.hit_test(110, 110), Some(4));
        // Inside the overlap: the higher-z surface's owner.
        assert_eq!(comp.hit_test(130, 130), Some(5));
        // Inside the high surface only: its owner.
        assert_eq!(comp.hit_test(160, 150), Some(5));
        // Outside both: nothing (the own rectangles do not
        // count — the pointer home is not a client surface).
        assert_eq!(comp.hit_test(10, 10), None);
        assert_eq!(comp.hit_test(512, 384), None);
        // Equal z: the later-noted surface wins (it draws last
        // in the stable z order).
        comp.note_surface(&SurfaceHeader::new(3, 100, 100, 50, 40, 0, 7));
        assert_eq!(comp.hit_test(110, 110), Some(7));
        // Forgetting the top surface drops the hit back to the
        // one underneath.
        comp.forget_surface(3);
        assert_eq!(comp.hit_test(110, 110), Some(4));
    }

    #[test]
    fn uptime_parts_split_ms_and_cap_hours() {
        assert_eq!(uptime_parts(0), (0, 0, 0));
        assert_eq!(uptime_parts(999), (0, 0, 0));
        assert_eq!(uptime_parts(1_000), (0, 0, 1));
        assert_eq!(uptime_parts(61_000), (0, 1, 1));
        assert_eq!(uptime_parts(3_661_000), (1, 1, 1));
        assert_eq!(uptime_parts(9 * 3_600_000 + 59 * 60_000 + 59_000), (9, 59, 59));
        // Past 99 hours the clock saturates at 99 hours — it
        // never wraps and never widens the bar (minutes/seconds
        // still tick from the truncated second count).
        assert_eq!(uptime_parts(100 * 3_600_000), (99, 0, 0));
        assert_eq!(uptime_parts(u64::MAX).0, 99);
    }

    #[test]
    fn format_u64_is_decimal_without_alloc() {
        let mut buf = [0u8; 20];
        assert_eq!(format_u64(0, &mut buf), 1);
        assert_eq!(&buf[..1], b"0");
        assert_eq!(format_u64(6, &mut buf), 1);
        assert_eq!(&buf[..1], b"6");
        assert_eq!(format_u64(42, &mut buf), 2);
        assert_eq!(&buf[..2], b"42");
        assert_eq!(format_u64(123456789, &mut buf), 9);
        assert_eq!(&buf[..9], b"123456789");
    }

    #[test]
    fn panel_paints_bar_uptime_and_apps_with_focused_inverted() {
        // Desktop Phase 3: the bar is PANEL_BG, the uptime text
        // reads "up 00:00:00" at the left, the apps follow as
        // "name:pid" entries, and the focused one draws inverted
        // (white cell backgrounds, bar-coloured strokes).
        use rustos_fb::font::glyph_for;
        let (mut fb, _backing) = fake_fb(SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize);
        let apps = [
            TaskInfo::from_pid_name(3, "sh"),
            TaskInfo::from_pid_name(5, "terminal"),
        ];
        draw_panel(&mut fb, Rect::full_screen(), 0, &apps, Some(5));
        // The bar's top-left corner is background (the 'u' glyph
        // has no stroke in its first row).
        assert_eq!(px(&fb, 0, 0), PANEL_BG);
        // Below the bar: untouched (the fake framebuffer starts
        // zeroed — the panel never paints past its 16 px).
        assert_eq!(px(&fb, 0, 16), Rgb::BLACK);
        assert_eq!(px(&fb, 1023, 767), Rgb::BLACK);
        // The text is really there: the 'u' cell (col 0) has
        // white stroke pixels — checked against the font table,
        // not hardcoded bits.
        let u = glyph_for(b'u');
        let mut strokes = 0;
        for (gy, bits) in u.iter().enumerate() {
            for gx in 0..8 {
                let on = bits & (0x80 >> gx) != 0;
                let got = px(&fb, gx, gy * 2);
                assert_eq!(got, if on { PANEL_FG } else { PANEL_BG });
                if on {
                    strokes += 1;
                }
            }
        }
        assert!(strokes > 0, "the 'u' glyph has strokes");
        // The uptime digits: the first '0' (col 3) renders from
        // the font table too.
        let zero = glyph_for(b'0');
        for (gy, bits) in zero.iter().enumerate() {
            for gx in 0..8 {
                let on = bits & (0x80 >> gx) != 0;
                assert_eq!(px(&fb, 3 * 8 + gx, gy * 2), if on { PANEL_FG } else { PANEL_BG });
            }
        }
        // Apps start at col 13 ("up 00:00:00" + two spaces):
        // "sh:3" is unfocused (bar background behind its
        // strokes), "terminal:5" is focused (white background).
        // The 's' of "sh" has no stroke in glyph row 0, so its
        // top-left pixel is the cell background.
        assert_eq!(px(&fb, 13 * 8, 0), PANEL_BG, "unfocused app cell bg");
        // The 't' of "terminal" (col 13 + 4 + 2 = 19) is focused:
        // its top-left pixel is white.
        assert_eq!(px(&fb, 19 * 8, 0), PANEL_FG, "focused app cell bg is white");
        // ...and its strokes are the bar colour, not white.
        let t = glyph_for(b't');
        let mut found_stroke = false;
        for (gy, bits) in t.iter().enumerate() {
            for gx in 0..8 {
                if bits & (0x80 >> gx) != 0 {
                    assert_eq!(px(&fb, 19 * 8 + gx, gy * 2), PANEL_BG);
                    found_stroke = true;
                }
            }
        }
        assert!(found_stroke, "the 't' glyph has strokes");
        // No focus at all: no cell is inverted.
        let (mut fb2, _backing) = fake_fb(SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize);
        draw_panel(&mut fb2, Rect::full_screen(), 0, &apps, None);
        assert_eq!(px(&fb2, 19 * 8, 0), PANEL_BG);
    }

    #[test]
    fn panel_ignores_damage_outside_the_bar_and_truncates_at_the_edge() {
        // Damage that does not touch the bar paints nothing —
        // the panel is one row, and a dirty rect below it is not
        // its business.
        let (mut fb, _backing) = fake_fb(SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize);
        fb.set_pixel(0, 0, Rgb::new(9, 9, 9));
        draw_panel(&mut fb, Rect::new(0, 100, 50, 50), 0, &[], None);
        assert_eq!(px(&fb, 0, 0), Rgb::new(9, 9, 9), "untouched");
        // Thirty apps do not panic and do not paint past the
        // screen: the text simply stops at the 128th cell.
        let apps: Vec<TaskInfo> = (0..30)
            .map(|i| TaskInfo::from_pid_name(100 + i, "compositor"))
            .collect();
        draw_panel(&mut fb, Rect::full_screen(), 3_661_000, &apps, Some(105));
        assert_eq!(px(&fb, 1023, 0), PANEL_BG, "last cell is bar bg, not a crash");
        assert_eq!(px(&fb, 0, 16), Rgb::BLACK, "still nothing below the bar");
    }
}
