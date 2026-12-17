//! `rust-compositor` — RustOS Linux compositor, first slice.
//!
//! The first real consumer of the supervisor's `SeatAccess`
//! capabilities: it takes its GPU and input fds from the seat,
//! modesets the display with DRM/KMS, renders one frame with wgpu,
//! and reads evdev input in a frame loop.
//!
//! The backend seam is [`Backend`]: [`RealBackend`] does the real
//! DRM + wgpu work, [`SoftwareBackend`] does the same DRM work
//! with CPU rasterizing (the binary falls back to it when wgpu
//! finds no adapter), and [`MockBackend`] runs the same frame loop
//! headlessly (this VM has no GPU, no wgpu adapter, no DRM — the
//! mock is what the tests run). The display backend is the only
//! thing the mock replaces: fd intake, input parsing, and the
//! seat-switch re-request are identical in both modes.
//!
//! See the crate README for the fd contract, the backend choice,
//! and what is NOT in this slice.

pub mod backend;
pub mod backend_mock;
pub mod backend_real;
pub mod backend_software;
pub mod compositor;
pub mod drm;
pub mod frame;
pub mod input;
pub mod seat;
pub mod wayland;
pub mod windows;

pub use backend::Backend;
pub use backend_mock::MockBackend;
pub use backend_real::RealBackend;
pub use backend_software::SoftwareBackend;
pub use compositor::Compositor;
pub use frame::{first_frame, Color, Frame, Image, Rect};
pub use input::{InputBatch, InputEvent, InputReader, KeyEvent, KeyState, PointerEvent};
pub use seat::SeatLink;
pub use wayland::{default_socket_path, WaylandServer};
