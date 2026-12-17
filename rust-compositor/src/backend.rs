//! The backend seam: what the compositor needs from a display.
//!
//! One trait, three implementations. [`RealBackend`](crate::RealBackend)
//! does the real DRM/KMS + wgpu work; [`SoftwareBackend`](crate::SoftwareBackend)
//! does the same DRM/KMS work with CPU rasterizing;
//! [`MockBackend`](crate::MockBackend)
//! runs the same frame loop headlessly. The display backend is the
//! only thing that differs between them: fd intake, input parsing,
//! and the seat-switch re-request are identical in both modes.
//!
//! The trait takes ownership of the GPU fd at `init`: the real
//! backend keeps it as its DRM card for the life of the process,
//! the mock validates it and drops it.

use std::os::fd::OwnedFd;

use crate::frame::Frame;

/// A display: modeset once, then present frames.
pub trait Backend {
    /// Take the GPU fd and bring the display up. Returns the
    /// framebuffer size in pixels. A real backend modesets here;
    /// a mock validates the fd and reports its configured size.
    /// An error here is fatal for the process (the compositor
    /// cannot run without a display).
    fn init(&mut self, gpu: Option<OwnedFd>) -> Result<(u32, u32), String>;

    /// Present one frame. A transient failure (e.g. the session
    /// lost DRM master during a switch) is an error the caller
    /// logs and retries next frame — it is not fatal.
    fn present(&mut self, frame: &Frame) -> Result<(), String>;

    /// Tear the display down (disable the CRTC on the real
    /// backend; a no-op on the mock). Best effort, never fails.
    fn shutdown(&mut self) {}

    /// A name for the log line (`drm+wgpu`, `mock`).
    fn name(&self) -> &'static str;
}
