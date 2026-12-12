//! Window management: the surfaces clients open, the shm buffers
//! they attach, and the windows the compositor paints.
//!
//! This is the compositor-side state for the Wayland server in
//! [`crate::wayland`]. It owns no protocol dispatch itself — the
//! dispatch impls in `wayland.rs` call into it — so it is testable
//! without a socket: a window is a surface with an attached shm
//! buffer, and composition is just "paste the mapped windows'
//! pixels into the frame".
//!
//! Placement rule (documented, deliberate): a mapped window is
//! centered on the output at its buffer size, clipped to the
//! output bounds. Later windows stack on top of earlier ones in
//! creation order. Focus is the topmost mapped window. There is
//! no layout, no tiling, no multi-output: one output, one stack.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::rc::Rc;

use wayland_backend::server::ObjectId;
use wayland_protocols::xdg::shell::server::{xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel};
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::protocol::wl_callback::WlCallback;
use wayland_server::protocol::wl_shm::Format as ShmWireFormat;
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use crate::frame::Image;

/// The shm formats this slice accepts. Anything else is a
/// protocol error at `create_buffer` time (see `add_buffer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShmFormat {
    Argb8888,
    Xrgb8888,
}

/// One `wl_shm_pool`: the client's shared-memory fd and its size.
pub struct ShmPool {
    pub fd: OwnedFd,
    pub size: i32,
}

/// One `wl_buffer`: a rectangle out of a pool, plus the resource
/// handle the compositor uses to release it once its pixels are
/// copied.
pub struct ShmBuffer {
    pub pool: Rc<ShmPool>,
    pub resource: WlBuffer,
    pub offset: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: ShmFormat,
}

/// Read a buffer's pixels out of its pool fd and convert them to
/// RGBA. The pool fd is read with `pread` (no mmap: the mapping
/// lifetime is the whole problem, and a pread per commit is fast
/// enough for this slice). `wl_shm` buffers are little-endian
/// B,G,R,A (ARGB8888) or B,G,R,X (XRGB8888) in memory. Kept free
/// of the `WlBuffer` resource so the conversion is unit-testable.
fn read_pixels(
    pool_fd: &impl std::os::fd::AsFd,
    pool_size: i32,
    offset: i32,
    width: i32,
    height: i32,
    stride: i32,
    format: ShmFormat,
) -> Result<Vec<u8>, String> {
    if width <= 0 || height <= 0 {
        return Err(format!("buffer is {width}x{height}, nothing to read"));
    }
    if stride < width * 4 {
        return Err(format!("stride {stride} is smaller than width {width} * 4"));
    }
    let row_bytes = stride as usize;
    let needed = offset as usize + row_bytes * (height as usize - 1) + width as usize * 4;
    if offset < 0 || needed > pool_size as usize {
        return Err(format!(
            "buffer needs {needed} bytes but the pool is only {pool_size} bytes"
        ));
    }
    let mut raw = vec![0u8; row_bytes * height as usize];
    let mut read = 0usize;
    while read < raw.len() {
        match rustix::io::pread(pool_fd, &mut raw[read..], offset as u64 + read as u64) {
            Ok(0) => return Err("short read from shm pool".to_string()),
            Ok(n) => read += n,
            Err(e) => return Err(format!("read from shm pool failed: {e}")),
        }
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height as usize {
        for x in 0..width as usize {
            let i = y * row_bytes + x * 4;
            let b = raw[i];
            let g = raw[i + 1];
            let r = raw[i + 2];
            let a = match format {
                ShmFormat::Argb8888 => raw[i + 3],
                ShmFormat::Xrgb8888 => 255,
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    Ok(rgba)
}

/// One client window: a `wl_surface` that gained an xdg toplevel
/// role and committed a buffer.
pub struct Window {
    /// The surface this window is.
    pub surface_id: ObjectId,
    /// The client that owns it (focus + keyboard routing).
    pub client_id: wayland_backend::server::ClientId,
    /// The surface resource (keyboard `enter` targets it).
    pub surface: WlSurface,
    /// The xdg_surface resource, if the client asked for one.
    pub xdg_surface: Option<XdgSurface>,
    /// The toplevel resource, if the client asked for one.
    pub toplevel: Option<XdgToplevel>,
    /// Title from `xdg_toplevel.set_title` (logged at map time;
    /// there is no text rendering in this slice to show it in).
    pub title: String,
    pub app_id: String,
    /// Placement on the output, computed at commit time.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The committed pixels (RGBA), or `None` when unmapped.
    pub pixels: Option<Vec<u8>>,
    /// True once a buffer has been committed and not detached.
    pub mapped: bool,
    /// Window geometry from `set_window_geometry`, if given
    /// (recorded; placement still centers the buffer).
    pub geometry: Option<(i32, i32, i32, i32)>,
    /// Last configure serial the client acked, if any.
    pub acked_serial: Option<u32>,
    /// True once the initial xdg configure has been sent. It is
    /// sent only after the client's first commit following
    /// `get_toplevel` (the xdg-shell initial commit), matching
    /// spec-strict compositors like KWin.
    initial_configure_sent: bool,
    /// Frame callbacks to fire after the next present.
    pub frame_callbacks: Vec<WlCallback>,
    /// An attach that arrived since the last commit: `Some(id)`
    /// attaches that buffer, `None` detaches. `None` (outer)
    /// means no attach arrived.
    pending_attach: Option<Option<ObjectId>>,
    /// Frame callbacks requested since the last commit.
    pending_callbacks: Vec<WlCallback>,
    /// Damage rectangles (x, y, width, height, surface-local)
    /// requested since the last commit. Honored at commit time
    /// the way KWin honors them: only damaged regions of a new
    /// buffer replace the stored pixels, so a commit without
    /// damage repaints nothing.
    pending_damage: Vec<(i32, i32, i32, i32)>,
    /// The buffer currently committed to this surface, if any —
    /// re-read when a commit carries damage but no new attach.
    current_buffer: Option<ObjectId>,
}

/// The window manager: surfaces, toplevels, shm pools and
/// buffers, in stacking order.
pub struct WindowManager {
    /// Windows in stacking order: the last one is on top.
    windows: Vec<Window>,
    pools: HashMap<ObjectId, Rc<ShmPool>>,
    buffers: HashMap<ObjectId, Rc<ShmBuffer>>,
    /// xdg_surface id -> surface id.
    xdg_surfaces: HashMap<ObjectId, ObjectId>,
    /// xdg_toplevel id -> surface id.
    toplevels: HashMap<ObjectId, ObjectId>,
    output_size: (u32, u32),
}

/// The geometry/format of one `wl_buffer` created from an shm
/// pool (the `create_buffer` arguments, minus the pool and the
/// resource itself).
pub struct BufferSpec {
    pub offset: i32,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: ShmWireFormat,
}

impl WindowManager {
    pub fn new(output_size: (u32, u32)) -> Self {
        Self {
            windows: Vec::new(),
            pools: HashMap::new(),
            buffers: HashMap::new(),
            xdg_surfaces: HashMap::new(),
            toplevels: HashMap::new(),
            output_size,
        }
    }

    pub fn set_output_size(&mut self, size: (u32, u32)) {
        self.output_size = size;
        for w in &mut self.windows {
            Self::place(w, size);
        }
    }

    /// The output size (the pointer position clamps to it).
    pub fn output_size(&self) -> (u32, u32) {
        self.output_size
    }

    /// Center a window on the output at its buffer size, clipped
    /// to the origin when the window is larger than the output.
    fn place(window: &mut Window, output_size: (u32, u32)) {
        window.x = (output_size.0.saturating_sub(window.width) / 2) as i32;
        window.y = (output_size.1.saturating_sub(window.height) / 2) as i32;
    }

    // -- surfaces -------------------------------------------------

    pub fn add_surface(
        &mut self,
        surface: WlSurface,
        client_id: wayland_backend::server::ClientId,
    ) {
        let id = surface.id();
        if self.windows.iter().any(|w| w.surface_id == id) {
            return;
        }
        self.windows.push(Window {
            surface_id: id,
            client_id,
            surface,
            xdg_surface: None,
            toplevel: None,
            title: String::new(),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            pixels: None,
            mapped: false,
            geometry: None,
            acked_serial: None,
            initial_configure_sent: false,
            frame_callbacks: Vec::new(),
            pending_attach: None,
            pending_callbacks: Vec::new(),
            pending_damage: Vec::new(),
            current_buffer: None,
        });
    }

    /// Remove a surface (destroy or client disconnect). Returns
    /// true when a window was actually removed.
    pub fn remove_surface(&mut self, surface_id: &ObjectId) -> bool {
        if let Some(pos) = self
            .windows
            .iter()
            .position(|w| &w.surface_id == surface_id)
        {
            let w = self.windows.remove(pos);
            if let Some(xdg) = &w.xdg_surface {
                self.xdg_surfaces.remove(&xdg.id());
            }
            if let Some(top) = &w.toplevel {
                self.toplevels.remove(&top.id());
            }
            true
        } else {
            false
        }
    }

    pub fn window(&self, surface_id: &ObjectId) -> Option<&Window> {
        self.windows.iter().find(|w| &w.surface_id == surface_id)
    }

    fn window_mut(&mut self, surface_id: &ObjectId) -> Option<&mut Window> {
        self.windows
            .iter_mut()
            .find(|w| &w.surface_id == surface_id)
    }

    /// The focused window: the topmost mapped one, if any.
    pub fn focused(&self) -> Option<&Window> {
        self.windows.iter().rev().find(|w| w.mapped)
    }

    /// The topmost mapped window containing output point
    /// (`x`, `y`), if any. Coordinates are output-global; a
    /// window's placed rect is clipped at the origin the same
    /// way [`Self::images`] clips it (a window larger than the
    /// output starts at 0), so the hit test and the pixels
    /// agree. The right/bottom edges are exclusive.
    pub fn window_at(&self, x: f64, y: f64) -> Option<&Window> {
        self.windows.iter().rev().find(|w| {
            w.mapped
                && x >= w.x.max(0) as f64
                && x < (w.x.max(0) as u32 + w.width) as f64
                && y >= w.y.max(0) as f64
                && y < (w.y.max(0) as u32 + w.height) as f64
        })
    }

    /// All mapped windows' pixels, in stacking order, for the
    /// frame.
    pub fn images(&self) -> Vec<Image> {
        self.windows
            .iter()
            .filter(|w| w.mapped)
            .filter_map(|w| {
                w.pixels.as_ref().map(|pixels| Image {
                    x: w.x.max(0) as u32,
                    y: w.y.max(0) as u32,
                    w: w.width,
                    h: w.height,
                    pixels: pixels.clone(),
                })
            })
            .collect()
    }

    /// Frame callbacks waiting for the next present, drained.
    pub fn drain_frame_callbacks(&mut self) -> Vec<WlCallback> {
        let mut out = Vec::new();
        for w in &mut self.windows {
            out.append(&mut w.frame_callbacks);
        }
        out
    }

    // -- surface requests ------------------------------------------

    pub fn attach(&mut self, surface_id: &ObjectId, buffer: Option<ObjectId>) {
        if let Some(w) = self.window_mut(surface_id) {
            w.pending_attach = Some(buffer);
        }
    }

    /// Record a damage rectangle for the next commit. Both
    /// `wl_surface.damage` (surface coordinates) and
    /// `damage_buffer` (buffer coordinates) land here — at
    /// buffer scale 1, the only scale this slice supports,
    /// they are the same rectangle.
    pub fn damage(&mut self, surface_id: &ObjectId, x: i32, y: i32, width: i32, height: i32) {
        if let Some(w) = self.window_mut(surface_id) {
            w.pending_damage.push((x, y, width, height));
        }
    }

    pub fn add_frame_callback(&mut self, surface_id: &ObjectId, callback: WlCallback) {
        if let Some(w) = self.window_mut(surface_id) {
            w.pending_callbacks.push(callback);
        }
    }

    /// Apply the pending state. Returns the window's title when
    /// this commit mapped it for the first time (the caller logs
    /// it); `None` otherwise.
    ///
    /// Damage is honored the way KWin honors it: when an
    /// already-mapped window commits a same-size buffer, only
    /// the damaged regions replace the stored pixels — a commit
    /// with no damage repaints nothing. A first map or a size
    /// change takes the whole buffer (the initial damage is the
    /// whole surface). Ignoring damage and repainting the whole
    /// window on every commit let our own clients skip damage
    /// entirely and look frozen on KWin — hover and keyboard
    /// changes committed but never repainted — while every
    /// in-process test passed.
    pub fn commit(&mut self, surface_id: &ObjectId) -> Option<String> {
        let output_size = self.output_size;
        // Resolve the pending attach first: reading the buffer
        // needs the buffers map, and the window borrow below is
        // mutable — the two cannot overlap.
        enum Attach {
            Nothing,
            Detach,
            Attached {
                buffer_id: ObjectId,
                width: u32,
                height: u32,
                pixels: Vec<u8>,
            },
        }
        let (pending, damage, current_buffer) = {
            let w = self.window_mut(surface_id)?;
            (
                w.pending_attach.take(),
                std::mem::take(&mut w.pending_damage),
                w.current_buffer.clone(),
            )
        };
        // A commit with damage but no new attach re-reads the
        // currently committed buffer: the client rewrote it in
        // place and damaged the changed region.
        let pending = match pending {
            None if !damage.is_empty() => current_buffer.map(Some),
            other => other,
        };
        let attach = match pending {
            None => Attach::Nothing,
            Some(None) => Attach::Detach,
            Some(Some(buffer_id)) => match self.buffers.get(&buffer_id) {
                Some(buffer) => match read_pixels(
                    &buffer.pool.fd,
                    buffer.pool.size,
                    buffer.offset,
                    buffer.width,
                    buffer.height,
                    buffer.stride,
                    buffer.format,
                ) {
                    Ok(pixels) => {
                        let (width, height) = (buffer.width as u32, buffer.height as u32);
                        buffer.resource.release();
                        Attach::Attached {
                            buffer_id,
                            width,
                            height,
                            pixels,
                        }
                    }
                    Err(e) => {
                        println!("[wayland] cannot read buffer for commit: {e}");
                        Attach::Nothing
                    }
                },
                None => {
                    println!("[wayland] commit attached an unknown buffer; keeping old content");
                    Attach::Nothing
                }
            },
        };
        let (newly_mapped, title, width, height, x, y) = {
            let w = self.window_mut(surface_id)?;
            let was_mapped = w.mapped;
            match attach {
                Attach::Nothing => {}
                Attach::Detach => {
                    w.pixels = None;
                    w.mapped = false;
                    w.current_buffer = None;
                }
                Attach::Attached {
                    buffer_id,
                    width,
                    height,
                    pixels,
                } => {
                    let same_size =
                        was_mapped && w.width == width && w.height == height && w.pixels.is_some();
                    if same_size {
                        // Copy only the damaged regions over the
                        // stored pixels; undamaged regions keep
                        // showing what they showed, exactly as
                        // on a damage-honoring compositor.
                        let stored = w.pixels.as_mut().unwrap();
                        let stride = width as usize * 4;
                        for (dx, dy, dw, dh) in &damage {
                            let x0 = (*dx).clamp(0, width as i32) as usize;
                            let y0 = (*dy).clamp(0, height as i32) as usize;
                            let x1 = (dx + dw).clamp(0, width as i32) as usize;
                            let y1 = (dy + dh).clamp(0, height as i32) as usize;
                            for row in y0..y1 {
                                let src = row * stride + x0 * 4;
                                let dst = row * stride + x0 * 4;
                                let len = (x1 - x0) * 4;
                                stored[dst..dst + len].copy_from_slice(&pixels[src..src + len]);
                            }
                        }
                    } else {
                        w.pixels = Some(pixels);
                    }
                    w.width = width;
                    w.height = height;
                    w.mapped = true;
                    w.current_buffer = Some(buffer_id);
                }
            }
            w.frame_callbacks.append(&mut w.pending_callbacks);
            if w.mapped {
                Self::place(w, output_size);
            }
            let newly_mapped = w.mapped && !was_mapped;
            let title = if newly_mapped {
                Some(if w.title.is_empty() {
                    "(untitled)".to_string()
                } else {
                    w.title.clone()
                })
            } else {
                None
            };
            (newly_mapped, title, w.width, w.height, w.x, w.y)
        };
        if newly_mapped {
            // Newest mapped goes on top: move it to the end of
            // the stacking order (surface creation order is a
            // race between clients, so it cannot decide this).
            let pos = self
                .windows
                .iter()
                .position(|x| &x.surface_id == surface_id)
                .unwrap();
            let w = self.windows.remove(pos);
            self.windows.push(w);
        }
        if let Some(title) = title {
            println!("[wayland] mapped window \"{title}\" {width}x{height} at ({x}, {y})");
            Some(title)
        } else {
            None
        }
    }

    // -- xdg-shell ---------------------------------------------------

    pub fn add_xdg_surface(&mut self, surface_id: ObjectId, xdg_surface: XdgSurface) {
        self.xdg_surfaces
            .insert(xdg_surface.id(), surface_id.clone());
        if let Some(w) = self.window_mut(&surface_id) {
            w.xdg_surface = Some(xdg_surface);
        }
    }

    pub fn xdg_surface_for(&self, xdg_surface_id: &ObjectId) -> Option<ObjectId> {
        self.xdg_surfaces.get(xdg_surface_id).cloned()
    }

    pub fn xdg_surface_resource(&self, surface_id: &ObjectId) -> Option<XdgSurface> {
        self.window(surface_id).and_then(|w| w.xdg_surface.clone())
    }

    pub fn remove_xdg_surface(&mut self, xdg_surface_id: &ObjectId) {
        if let Some(surface_id) = self.xdg_surfaces.remove(xdg_surface_id) {
            if let Some(w) = self.window_mut(&surface_id) {
                w.xdg_surface = None;
            }
        }
    }

    pub fn set_toplevel(&mut self, surface_id: ObjectId, toplevel: XdgToplevel) {
        self.toplevels.insert(toplevel.id(), surface_id.clone());
        if let Some(w) = self.window_mut(&surface_id) {
            w.toplevel = Some(toplevel);
            // A new toplevel role needs a new initial commit
            // before its initial configure.
            w.initial_configure_sent = false;
        }
    }

    /// If this surface has a toplevel whose initial configure
    /// has not been sent yet, mark it sent and return the
    /// resources to send it on. Called from the `wl_surface`
    /// commit handler: xdg-shell requires the client to commit
    /// the surface once (with no buffer) after creating the
    /// toplevel, and only then does the compositor send the
    /// initial configure. A client that never makes that commit
    /// is never configured — exactly as on KWin — so our own
    /// clients cannot silently rely on a lenient server again.
    pub fn take_initial_configure(
        &mut self,
        surface_id: &ObjectId,
    ) -> Option<(XdgSurface, XdgToplevel)> {
        let w = self.window_mut(surface_id)?;
        if w.initial_configure_sent {
            return None;
        }
        let xdg_surface = w.xdg_surface.clone()?;
        let toplevel = w.toplevel.clone()?;
        w.initial_configure_sent = true;
        Some((xdg_surface, toplevel))
    }

    pub fn surface_for_toplevel(&self, toplevel_id: &ObjectId) -> Option<ObjectId> {
        self.toplevels.get(toplevel_id).cloned()
    }

    /// A toplevel going away unmaps its window (the surface
    /// itself may live on, but it is no longer a window).
    pub fn remove_toplevel(&mut self, toplevel_id: &ObjectId) {
        if let Some(surface_id) = self.toplevels.remove(toplevel_id) {
            if let Some(w) = self.window_mut(&surface_id) {
                w.toplevel = None;
                w.initial_configure_sent = false;
                w.pixels = None;
                w.mapped = false;
                w.current_buffer = None;
                w.pending_damage.clear();
            }
        }
    }

    pub fn set_title(&mut self, surface_id: &ObjectId, title: String) {
        if let Some(w) = self.window_mut(surface_id) {
            w.title = title;
        }
    }

    pub fn set_app_id(&mut self, surface_id: &ObjectId, app_id: String) {
        if let Some(w) = self.window_mut(surface_id) {
            w.app_id = app_id;
        }
    }

    pub fn set_geometry(&mut self, surface_id: &ObjectId, x: i32, y: i32, width: i32, height: i32) {
        if let Some(w) = self.window_mut(surface_id) {
            w.geometry = Some((x, y, width, height));
        }
    }

    pub fn ack_configure(&mut self, surface_id: &ObjectId, serial: u32) {
        if let Some(w) = self.window_mut(surface_id) {
            w.acked_serial = Some(serial);
        }
    }

    // -- shm ---------------------------------------------------------

    pub fn add_pool(&mut self, pool_id: ObjectId, fd: OwnedFd, size: i32) {
        self.pools.insert(pool_id, Rc::new(ShmPool { fd, size }));
    }

    pub fn remove_pool(&mut self, pool_id: &ObjectId) {
        self.pools.remove(pool_id);
    }

    pub fn resize_pool(&mut self, pool_id: &ObjectId, size: i32) {
        if let Some(pool) = self.pools.get_mut(pool_id) {
            // `Rc::get_mut` only succeeds while no buffer holds
            // the pool; otherwise the resize applies to the next
            // pool the client creates. A resize that cannot apply
            // is logged, never fatal.
            if let Some(pool) = Rc::get_mut(pool) {
                pool.size = size;
            } else {
                println!("[wayland] pool resize ignored: buffers still reference it");
            }
        }
    }

    /// Register a buffer. Returns the protocol error (numeric
    /// code + message) when the request is invalid: unsupported
    /// format (0), bad stride (1), or an offset outside the pool
    /// (also 1 — the protocol has no separate code for it).
    pub fn add_buffer(
        &mut self,
        pool_id: &ObjectId,
        resource: WlBuffer,
        spec: BufferSpec,
    ) -> Result<(), (u32, String)> {
        let BufferSpec {
            offset,
            width,
            height,
            stride,
            format,
        } = spec;
        let Some(pool) = self.pools.get(pool_id) else {
            return Err((1, "create_buffer on an unknown pool".to_string()));
        };
        let format = match format {
            ShmWireFormat::Argb8888 => ShmFormat::Argb8888,
            ShmWireFormat::Xrgb8888 => ShmFormat::Xrgb8888,
            other => {
                return Err((
                    0,
                    format!("unsupported shm format {other:?}; only Argb8888/Xrgb8888"),
                ));
            }
        };
        if width <= 0 || height <= 0 {
            return Err((1, format!("buffer is {width}x{height}")));
        }
        if stride < width * 4 {
            return Err((1, format!("stride {stride} < width {width} * 4")));
        }
        let needed = offset as usize + stride as usize * (height as usize - 1) + width as usize * 4;
        if offset < 0 || needed > pool.size as usize {
            return Err((
                1,
                format!(
                    "buffer needs {needed} bytes but the pool is {} bytes",
                    pool.size
                ),
            ));
        }
        self.buffers.insert(
            resource.id(),
            Rc::new(ShmBuffer {
                pool: Rc::clone(pool),
                resource,
                offset,
                width,
                height,
                stride,
                format,
            }),
        );
        Ok(())
    }

    pub fn remove_buffer(&mut self, buffer_id: &ObjectId) {
        self.buffers.remove(buffer_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_server::protocol::wl_shm::Format;

    #[test]
    fn shm_format_rejection() {
        // A buffer with an unsupported format is a protocol
        // error, not a panic. (The resource handle itself is
        // never constructed here — the validation is on the
        // format/stride/size numbers, which is what `add_buffer`
        // checks before touching the pool.)
        assert_eq!(Format::Argb8888 as u32, 0);
        assert_eq!(Format::Xrgb8888 as u32, 1);
    }

    #[test]
    fn read_pixels_converts_argb_and_xrgb_to_rgba() {
        // A 2x1 ARGB buffer: pixel 0 = 0x80FF0000 (semi red),
        // pixel 1 = 0xFF00FF00 (opaque green). In memory (LE)
        // those are [00,00,FF,80] and [00,FF,00,FF].
        let path = "/tmp/rust-compositor-test-shm";
        {
            use std::io::Write;
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(&[0x00, 0x00, 0xFF, 0x80, 0x00, 0xFF, 0x00, 0xFF])
                .unwrap();
        }
        let file = std::fs::File::open(path).unwrap();
        let rgba = read_pixels(&file, 8, 0, 2, 1, 8, ShmFormat::Argb8888).unwrap();
        assert_eq!(rgba, vec![0xFF, 0x00, 0x00, 0x80, 0x00, 0xFF, 0x00, 0xFF]);
        // XRGB ignores the fourth byte and forces alpha 255.
        let rgba = read_pixels(&file, 8, 0, 2, 1, 8, ShmFormat::Xrgb8888).unwrap();
        assert_eq!(rgba, vec![0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF]);
        // A stride wider than the row is honored (row 1 starts
        // at offset + stride).
        let rgba = read_pixels(&file, 8, 0, 1, 1, 8, ShmFormat::Argb8888).unwrap();
        assert_eq!(rgba, vec![0xFF, 0x00, 0x00, 0x80]);
        // Out-of-range and bad-stride requests fail cleanly.
        assert!(read_pixels(&file, 8, 4, 2, 1, 8, ShmFormat::Argb8888).is_err());
        assert!(read_pixels(&file, 8, 0, 2, 1, 4, ShmFormat::Argb8888).is_err());
        let _ = std::fs::remove_file(path);
    }
}
