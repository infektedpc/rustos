//! `rust-shell-host` — the rustos host for the tok-ui
//! web-component shell.
//!
//! The shell runtime (tok-js components + WM) owns components,
//! focus, and layout; this host owns the machine side: frame
//! intake, cursor sprite compositing, scanout (mock/PPM in the
//! sandbox, DRM dumb buffer on hardware), seat-input forwarding
//! in `rt_pointer` / `__rtDispatch` shape, timer ticks, and
//! the capability token + granted roots (host-side config,
//! token to the runtime on fd 3, never argv, never components).
//!
//! The runtime speaks the live framed protocol
//! (`--live-socket`); the legacy adapter remains for scripted
//! one-shot proofs. In `serve` mode the host can also spawn
//! and respawn the runtime itself (`spawn_runtime`), read real
//! evdev input fds from the seat daemon, and present to DRM
//! scanout — that is the desktop boot shape. See README.
//! Sandbox proof is not on-box proof.

pub mod config;
pub mod evdev;
pub mod frame;
pub mod host;
pub mod protocol;
pub mod provision;
pub mod scanout;
pub mod sha256;

pub use config::HostConfig;
pub use frame::FrameBuffer;
pub use host::{run_legacy_and_present, run_legacy_once, start_host, HostCore, HostHandle};
pub use protocol::SeatEvent;
pub use scanout::{DrmScanout, MockScanout, Scanout};
