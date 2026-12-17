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
//! Today's runtime is one-shot/scripted (PPM frame files); the
//! legacy adapter speaks that seam for proof, and the live
//! framed protocol is the documented runtime-side addition.
//! See README for both protocols, the on-box checklist, and
//! honest seams. Sandbox proof is not on-box proof.

pub mod config;
pub mod frame;
pub mod host;
pub mod protocol;
pub mod scanout;

pub use config::HostConfig;
pub use frame::FrameBuffer;
pub use host::{run_legacy_and_present, run_legacy_once, start_host, HostCore, HostHandle};
pub use protocol::SeatEvent;
pub use scanout::{DrmScanout, MockScanout, Scanout};
