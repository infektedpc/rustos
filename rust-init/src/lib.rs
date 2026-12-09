//! `rust-init` — RustOS Linux PID 1 prototype.
//!
//! A minimal, capability-passing service supervisor for a Linux kernel,
//! built from Part 3(a) of the RustOS Linux-compat design spec
//! (`~/workspace/goals/rustos-operating-system-build/LINUX_COMPAT_DESIGN.md`).
//!
//! The design: block SIGCHLD/SIGTERM/SIGINT, route them through a
//! signalfd into a single-threaded epoll loop (`polling`), spawn
//! services from TOML manifests, reap children with `waitpid`, and
//! restart them per policy. Orphaned grandchildren are reaped silently.
//! On shutdown, services are terminated and the system powers off.
//!
//! Unlike the bare-metal RustOS kernel, this crate targets a Linux
//! kernel, so it builds and tests on an ordinary Linux host.

pub mod control;
pub mod manifest;
pub mod mounts;
pub mod protocol;
pub mod seat;
pub mod signals;
pub mod supervisor;

pub use manifest::{Capability, Manifest, RestartPolicy, ServiceManifest};
pub use seat::{request_device_fd, request_gpu_fd, SeatConfig, SeatDaemon};
pub use supervisor::{ManagedService, ServiceConfig, Supervisor};
