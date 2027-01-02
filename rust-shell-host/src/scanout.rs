//! Scanout: where a composited frame lands.
//!
//! `MockScanout` is memory + optional PPM (sandbox proof).
//! `DrmScanout` is the hardware path: DRM/KMS modeset + dumb
//! buffer + RGBA->XRGB copy honoring pitch, the same present
//! shape as rust-compositor's `drm+cpu` software backend. The
//! modeset/attach code is duplicated in miniature here rather
//! than depending on rust-compositor (which drags wgpu/Wayland
//! into this binary); extracting a shared `rust-drm` crate is
//! the documented seam. No DRM card exists in the sandbox, so
//! the DRM path is compile-proven only until it runs on a
//! development workstation under QEMU.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;

use drm::buffer::{Buffer, DrmFourcc};
use drm::control::connector::{self, Info as ConnectorInfo};
use drm::control::crtc;
use drm::control::dumbbuffer::DumbBuffer;
use drm::control::framebuffer;
use drm::control::{Device as ControlDevice, Mode, ModeTypeFlags};
use drm::Device as DrmDevice;

use crate::frame::{copy_rgba_to_xrgb, FrameBuffer};

pub trait Scanout: Send {
    fn present(&mut self, frame: &FrameBuffer) -> Result<(), String>;
    fn name(&self) -> &'static str;
    /// Fixed hardware mode, when the scanout has one. The
    /// runtime viewport must match it exactly (no scaling yet),
    /// so the host spawns the runtime at this size.
    fn mode_size(&self) -> Option<(u32, u32)> {
        None
    }
    fn shutdown(&mut self) {}
}

/// Memory scanout: keeps the last presented frame as XRGB with a
/// configurable pitch (padding included, so pitch handling is
/// exercised in tests), optionally writing PPM per frame.
pub struct MockScanout {
    pub width: u32,
    pub height: u32,
    pub pitch: usize,
    pub xrgb: Vec<u8>,
    pub presented: u64,
    pub last_seq: Option<u64>,
    pub ppm_out: Option<PathBuf>,
}

impl MockScanout {
    pub fn new(ppm_out: Option<PathBuf>) -> Self {
        Self {
            width: 0,
            height: 0,
            pitch: 0,
            xrgb: Vec::new(),
            presented: 0,
            last_seq: None,
            ppm_out,
        }
    }

    /// XRGB pixel at (x, y) from the last presented frame.
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = y as usize * self.pitch + x as usize * 4;
        [
            self.xrgb[i],
            self.xrgb[i + 1],
            self.xrgb[i + 2],
            self.xrgb[i + 3],
        ]
    }
}

impl Scanout for MockScanout {
    fn present(&mut self, frame: &FrameBuffer) -> Result<(), String> {
        self.width = frame.width;
        self.height = frame.height;
        // Deliberately padded pitch: real dumb buffers do this.
        self.pitch = frame.width as usize * 4 + 64;
        self.xrgb = vec![0u8; self.pitch * frame.height as usize];
        copy_rgba_to_xrgb(
            &frame.rgba,
            frame.width,
            frame.height,
            frame.width as usize * 4,
            &mut self.xrgb,
            self.pitch,
        );
        self.presented += 1;
        self.last_seq = Some(frame.seq);
        if let Some(path) = &self.ppm_out {
            std::fs::write(path, frame.to_ppm())
                .map_err(|e| format!("cannot write PPM {}: {e}", path.display()))?;
        }
        Ok(())
    }
    fn name(&self) -> &'static str {
        "mock"
    }
}

struct DrmCard(OwnedFd);
impl AsFd for DrmCard {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl DrmDevice for DrmCard {}
impl ControlDevice for DrmCard {}

struct Modeset {
    crtc: crtc::Handle,
    connector: connector::Handle,
    mode: Mode,
    width: u32,
    height: u32,
}

fn modeset(card: &DrmCard) -> Result<Modeset, String> {
    let res = card
        .resource_handles()
        .map_err(|e| format!("cannot list DRM resources: {e}"))?;
    for conn_handle in res.connectors() {
        let conn: ConnectorInfo = card
            .get_connector(*conn_handle, true)
            .map_err(|e| format!("cannot read connector {conn_handle:?}: {e}"))?;
        if conn.state() != connector::State::Connected || conn.modes().is_empty() {
            continue;
        }
        let mode = conn
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .copied()
            .unwrap_or(conn.modes()[0]);
        let (width, height) = mode.size();
        let enc_handle = conn
            .current_encoder()
            .or_else(|| conn.encoders().first().copied())
            .ok_or_else(|| "connector has no encoder".to_string())?;
        let enc = card
            .get_encoder(enc_handle)
            .map_err(|e| format!("cannot read encoder {enc_handle:?}: {e}"))?;
        let crtc = match enc.crtc() {
            Some(crtc) => crtc,
            None => res
                .filter_crtcs(enc.possible_crtcs())
                .first()
                .copied()
                .ok_or_else(|| "no CRTC available for connector".to_string())?,
        };
        return Ok(Modeset {
            crtc,
            connector: *conn_handle,
            mode,
            width: width as u32,
            height: height as u32,
        });
    }
    Err("no connected DRM connector with modes".to_string())
}

/// Hardware scanout over a DRM dumb buffer. The GPU fd comes
/// from rust-init `SeatAccess(gpu)` (fd 3 by manifest order) or
/// a card path for bring-up. Frame size must match the mode:
/// the runtime viewport is configured to the mode size (the
/// host logs the mode at startup; scaling is a later seam).
pub struct DrmScanout {
    card: DrmCard,
    modeset: Modeset,
    dumb: DumbBuffer,
    fb: framebuffer::Handle,
    pub presented: u64,
}

impl DrmScanout {
    pub fn from_fd(fd: OwnedFd) -> Result<Self, String> {
        let card = DrmCard(fd);
        let modeset = modeset(&card)?;
        let dumb = card
            .create_dumb_buffer((modeset.width, modeset.height), DrmFourcc::Xrgb8888, 32)
            .map_err(|e| format!("cannot create dumb buffer: {e}"))?;
        let fb = card
            .add_framebuffer(&dumb, 24, 32)
            .map_err(|e| format!("cannot add framebuffer: {e}"))?;
        card.set_crtc(
            modeset.crtc,
            Some(fb),
            (0, 0),
            &[modeset.connector],
            Some(modeset.mode),
        )
        .map_err(|e| format!("cannot set CRTC: {e}"))?;
        Ok(Self {
            card,
            modeset,
            dumb,
            fb,
            presented: 0,
        })
    }

    pub fn from_card_path(path: &std::path::Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("cannot open DRM card {}: {e}", path.display()))?;
        Self::from_fd(OwnedFd::from(file))
    }

    pub fn mode_size(&self) -> (u32, u32) {
        (self.modeset.width, self.modeset.height)
    }
}

impl Scanout for DrmScanout {
    fn present(&mut self, frame: &FrameBuffer) -> Result<(), String> {
        if frame.width != self.modeset.width || frame.height != self.modeset.height {
            return Err(format!(
                "frame {}x{} does not match DRM mode {}x{} (configure runtime viewport to the mode)",
                frame.width, frame.height, self.modeset.width, self.modeset.height
            ));
        }
        let pitch = self.dumb.pitch() as usize;
        let mut mapping = self
            .card
            .map_dumb_buffer(&mut self.dumb)
            .map_err(|e| format!("cannot map dumb buffer: {e}"))?;
        copy_rgba_to_xrgb(
            &frame.rgba,
            frame.width,
            frame.height,
            frame.width as usize * 4,
            mapping.as_mut(),
            pitch,
        );
        drop(mapping);
        // Writing pixels is not enough on virtio-gpu: without a
        // dirty-fb notification the host keeps showing the
        // initial black scanout (proven on the development workstation
        // 2026-12-18 in rust-compositor, fixed there in 64c7b29;
        // same present shape here). Full-frame clip.
        let clip = drm::control::ClipRect::new(
            0,
            0,
            self.modeset.width.min(u16::MAX as u32) as u16,
            self.modeset.height.min(u16::MAX as u32) as u16,
        );
        self.card
            .dirty_framebuffer(self.fb, &[clip])
            .map_err(|e| format!("cannot mark framebuffer dirty: {e}"))?;
        self.presented += 1;
        Ok(())
    }
    fn name(&self) -> &'static str {
        "drm+cpu"
    }
    fn mode_size(&self) -> Option<(u32, u32)> {
        Some((self.modeset.width, self.modeset.height))
    }
    fn shutdown(&mut self) {
        let _ = self
            .card
            .set_crtc(self.modeset.crtc, None, (0, 0), &[], None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_present_xrgb_with_padded_pitch() {
        let mut rgba = vec![0u8; 16 * 16 * 4];
        rgba[0..4].copy_from_slice(&[10, 20, 30, 255]);
        let frame = FrameBuffer::new(16, 16, 5, "default", 0, 0, rgba).unwrap();
        let mut mock = MockScanout::new(None);
        mock.present(&frame).unwrap();
        assert_eq!(mock.pixel(0, 0), [30, 20, 10, 0]);
        assert_eq!(mock.presented, 1);
        assert_eq!(mock.last_seq, Some(5));
        assert!(mock.pitch > 16 * 4);
    }

    #[test]
    fn drm_on_non_drm_fd_fails_cleanly() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let err = DrmScanout::from_fd(OwnedFd::from(null))
            .err()
            .expect("must fail");
        assert!(
            err.contains("DRM") || err.contains("connector") || err.contains("resources"),
            "{err}"
        );
    }
}
