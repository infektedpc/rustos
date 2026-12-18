//! The software backend: DRM/KMS modeset + CPU rasterize + dumb-buffer scanout.
//!
//! The same display half as the real backend — modeset and
//! dumb-buffer attach — but the frame is painted on the CPU
//! instead of by wgpu: [`Frame::rasterize_into`] fills a reused
//! RGBA buffer, and the buffer is copied into the mapped dumb
//! buffer (RGBA -> XRGB). No wgpu, no Vulkan, no GL libraries:
//! this runs anywhere a DRM card exists — the QEMU guest with
//! virtio-gpu, risky's 2D GPU, or real hardware with no GPU stack
//! at all.
//!
//! Two honest differences from the real backend: the WGSL shader
//! takes at most 8 rectangles per frame, the rasterizer takes
//! every rect; and the rasterizer reuses one RGBA buffer instead
//! of allocating per frame (about 3 MB at 1024x768).

use std::os::fd::OwnedFd;

use drm::buffer::Buffer;
use drm::control::dumbbuffer::DumbBuffer;
use drm::control::framebuffer;
use drm::control::Device as ControlDevice;

use crate::backend::Backend;
use crate::drm::{attach_scanout, disable_crtc, flush_scanout, modeset, DrmCard, Modeset};
use crate::frame::Frame;

pub struct SoftwareBackend {
    card: Option<DrmCard>,
    modeset: Option<Modeset>,
    dumb: Option<DumbBuffer>,
    fb: Option<framebuffer::Handle>,
    width: u32,
    height: u32,
    /// Reused RGBA scratch buffer, `width * height * 4` bytes.
    rgba: Vec<u8>,
}

impl SoftwareBackend {
    pub fn new() -> Self {
        Self {
            card: None,
            modeset: None,
            dumb: None,
            fb: None,
            width: 0,
            height: 0,
            rgba: Vec::new(),
        }
    }
}

impl Default for SoftwareBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Copy an RGBA buffer into an XRGB buffer, row by row, honoring
/// both pitches. Pure pixels: no DRM, no fd, so the tests can
/// drive it directly.
fn copy_rgba_to_xrgb(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    for y in 0..height as usize {
        let src_row = &src[y * src_stride..];
        let dst_row = &mut dst[y * dst_stride..];
        for x in 0..width as usize {
            // RGBA -> XRGB: B, G, R, 0.
            dst_row[x * 4] = src_row[x * 4 + 2];
            dst_row[x * 4 + 1] = src_row[x * 4 + 1];
            dst_row[x * 4 + 2] = src_row[x * 4];
            dst_row[x * 4 + 3] = 0;
        }
    }
}

impl Backend for SoftwareBackend {
    fn init(&mut self, gpu: Option<OwnedFd>) -> Result<(u32, u32), String> {
        let gpu = gpu.ok_or_else(|| "no GPU fd passed to the software backend".to_string())?;
        let card = DrmCard(gpu);
        let ms = modeset(&card)?;
        let (dumb, fb) = attach_scanout(&card, &ms)?;
        let (width, height) = (ms.width, ms.height);
        self.rgba = vec![0u8; (width as usize) * (height as usize) * 4];
        self.card = Some(card);
        self.modeset = Some(ms);
        self.dumb = Some(dumb);
        self.fb = Some(fb);
        self.width = width;
        self.height = height;
        Ok((width, height))
    }

    fn present(&mut self, frame: &Frame) -> Result<(), String> {
        let card = self
            .card
            .as_ref()
            .ok_or("software backend not initialized")?;
        let dumb = self
            .dumb
            .as_mut()
            .ok_or("software backend not initialized")?;
        frame.rasterize_into(&mut self.rgba, self.width, self.height);
        // Read the pitch before mapping: the mapping borrows
        // the dumb buffer mutably, so no other borrow of it can
        // be live while the mapping exists.
        let dumb_pitch = dumb.pitch() as usize;
        let mut mapping = card
            .map_dumb_buffer(dumb)
            .map_err(|e| format!("cannot map dumb buffer: {e}"))?;
        let dst = mapping.as_mut();
        copy_rgba_to_xrgb(
            &self.rgba,
            self.width,
            self.height,
            (self.width as usize) * 4,
            dst,
            dumb_pitch,
        );
        drop(mapping);
        let fb = self.fb.ok_or("software backend not initialized")?;
        flush_scanout(card, fb, self.width, self.height)
    }

    fn shutdown(&mut self) {
        // Disable the CRTC so the display goes dark instead of
        // freezing on the last frame; the dumb buffer and fb are
        // dropped with the backend.
        if let (Some(card), Some(ms)) = (&self.card, &self.modeset) {
            disable_crtc(card, ms.crtc);
        }
        self.card = None;
        self.modeset = None;
    }

    fn name(&self) -> &'static str {
        "drm+cpu"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_on_a_non_drm_fd_fails_cleanly() {
        // /dev/null is a valid fd but not a DRM device: the
        // modeset ioctl fails and `init` returns a clear error
        // instead of panicking. This is the whole software-backend
        // test that can run on this VM.
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::OwnedFd::from(null);
        let mut backend = SoftwareBackend::new();
        let err = backend.init(Some(fd)).unwrap_err();
        assert!(
            err.contains("DRM") || err.contains("connector") || err.contains("resources"),
            "{err}"
        );
    }

    #[test]
    fn init_without_a_gpu_fd_fails_cleanly() {
        let mut backend = SoftwareBackend::new();
        let err = backend.init(None).unwrap_err();
        assert!(err.contains("no GPU fd"), "{err}");
    }

    #[test]
    fn present_before_init_fails_cleanly() {
        let mut backend = SoftwareBackend::new();
        let frame = crate::frame::first_frame(64, 48);
        let err = backend.present(&frame).unwrap_err();
        assert!(err.contains("not initialized"), "{err}");
    }

    #[test]
    fn rgba_to_xrgb_swaps_red_and_blue_and_drops_alpha() {
        // 2x1 frame, src stride 8 (padded), dst stride 12 (padded).
        let src = [10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut dst = [0xFFu8; 24];
        copy_rgba_to_xrgb(&src, 2, 1, 8, &mut dst, 12);
        // Pixel 0: RGBA(10, 20, 30) -> XRGB(30, 20, 10, 0).
        assert_eq!(&dst[0..4], &[30, 20, 10, 0]);
        // Pixel 1: RGBA(40, 50, 60) -> XRGB(60, 50, 40, 0).
        assert_eq!(&dst[4..8], &[60, 50, 40, 0]);
        // Padding untouched.
        assert_eq!(&dst[8..12], &[0xFF; 4]);
    }
}
