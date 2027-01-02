//! DRM/KMS: the card wrapper and the modeset.
//!
//! The `drm` crate (0.14) is pure Rust bindings — no libdrm at
//! link time — so this compiles on the build host even though
//! libdrm-dev is not installed. Nothing here runs on this VM
//! (there is no DRM node); it runs on the development workstation and in the QEMU
//! guest, where virtio-gpu presents a DRM card.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use drm::buffer::DrmFourcc;
use drm::control::connector::{self, Info as ConnectorInfo};
use drm::control::crtc;
use drm::control::{Device as ControlDevice, Mode, ModeTypeFlags};
use drm::Device as DrmDevice;

/// A DRM card: the GPU fd the seat handed over, wrapped so the
/// `drm` traits apply to it.
pub struct DrmCard(pub OwnedFd);

impl AsFd for DrmCard {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl DrmDevice for DrmCard {}

impl ControlDevice for DrmCard {}

/// What the modeset found: the CRTC, connector, mode, and size.
pub struct Modeset {
    pub crtc: crtc::Handle,
    pub connector: connector::Handle,
    pub mode: Mode,
    pub width: u32,
    pub height: u32,
}

/// Modeset the card to the preferred mode of the first connected
/// connector. The CRTC is picked from the connector's current
/// encoder when one is set, else the first CRTC the encoder can
/// drive. Single output only — multi-output is a later piece.
pub fn modeset(card: &DrmCard) -> Result<Modeset, String> {
    let res = card
        .resource_handles()
        .map_err(|e| format!("cannot list DRM resources: {e}"))?;
    for conn_handle in res.connectors() {
        // Force-probe as master so the connector metadata is fresh.
        let conn: ConnectorInfo = card
            .get_connector(*conn_handle, true)
            .map_err(|e| format!("cannot read connector {conn_handle:?}: {e}"))?;
        if conn.state() != connector::State::Connected || conn.modes().is_empty() {
            continue;
        }
        let mode = pick_mode(&conn);
        let (width, height) = mode.size();
        let crtc = pick_crtc(card, &conn, &res)?;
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

/// The connector's preferred mode, else its first mode.
fn pick_mode(conn: &ConnectorInfo) -> Mode {
    conn.modes()
        .iter()
        .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        .copied()
        .unwrap_or(conn.modes()[0])
}

/// The CRTC for a connector: the current encoder's CRTC when set,
/// else the first CRTC in the encoder's possible set that the card
/// actually has.
fn pick_crtc(
    card: &DrmCard,
    conn: &ConnectorInfo,
    res: &drm::control::ResourceHandles,
) -> Result<crtc::Handle, String> {
    let enc_handle = conn
        .current_encoder()
        .or_else(|| conn.encoders().first().copied())
        .ok_or_else(|| "connector has no encoder".to_string())?;
    let enc = card
        .get_encoder(enc_handle)
        .map_err(|e| format!("cannot read encoder {enc_handle:?}: {e}"))?;
    if let Some(crtc) = enc.crtc() {
        return Ok(crtc);
    }
    res.filter_crtcs(enc.possible_crtcs())
        .first()
        .copied()
        .ok_or_else(|| "no CRTC available for connector".to_string())
}

/// Create a dumb buffer + framebuffer for a modeset, and attach
/// it to the CRTC (the scanout). Returns the buffer and its fb
/// handle; the caller keeps both alive for the life of the
/// display and maps the buffer to write pixels into it.
pub fn attach_scanout(
    card: &DrmCard,
    modeset: &Modeset,
) -> Result<
    (
        drm::control::dumbbuffer::DumbBuffer,
        drm::control::framebuffer::Handle,
    ),
    String,
> {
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
    Ok((dumb, fb))
}

/// Tell the kernel the scanout framebuffer changed. Writing
/// pixels into the dumb buffer is not enough on virtio-gpu:
/// without a dirty-fb notification (or a page flip) the host
/// keeps showing the initial black scanout forever — proven
/// on-box 2026-12-18, compositor up and windows mapped with a
/// black QEMU window. Full-frame clip; damage tracking is a
/// later refinement.
pub fn flush_scanout(
    card: &DrmCard,
    fb: drm::control::framebuffer::Handle,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let clip = drm::control::ClipRect::new(
        0,
        0,
        width.min(u16::MAX as u32) as u16,
        height.min(u16::MAX as u32) as u16,
    );
    card.dirty_framebuffer(fb, &[clip])
        .map_err(|e| format!("cannot mark framebuffer dirty: {e}"))
}

/// Disable a CRTC (best effort; used on shutdown).
pub fn disable_crtc(card: &DrmCard, crtc: crtc::Handle) {
    let _ = card.set_crtc(crtc, None, (0, 0), &[], None);
}
