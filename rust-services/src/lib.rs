//! `rust-services` — the RustOS hardware services layer and
//! principal registry.
//!
//! rustos is an agentic OS: human sessions, shell components,
//! agents, and tasks are all principals in one registry, and
//! every one of them goes through the same hello, the same
//! dispatch, and the same capability gate (AGENTIC.md §3).
//! Principals never touch hardware directly: they send
//! messages to this daemon, which checks grants and does the
//! real work on Linux — files, processes, system info, seat
//! snapshot — and audit-logs every act, denials included.
//!
//! One JSON message protocol on both doors: NDJSON over a Unix
//! socket here, WebSocket later. Browsers speak JSON natively,
//! which is why this layer is JSON while `initctl` (local-only)
//! is postcard. See the crate README for the full protocol
//! spec and the honest NOT-here list.

pub mod approval;
pub mod audit;
pub mod base64;
pub mod caps;
pub mod identity;
pub mod protocol;
pub mod server;
pub mod services;
pub mod sha256;

pub use approval::{ApprovedGrant, PendingRequest, StateStore, Ttl};
pub use audit::{verify_chain, AuditLog, AUDIT_RING_CAPACITY};
pub use caps::{Capabilities, Grant};
pub use identity::{Identity, IdentityKind, TokenProof};
pub use protocol::{Config, ParsedConfig, SvcError, MAX_LINE_BYTES, PROTOCOL_VERSION};
pub use server::{
    bind, serve, Auth, DEFAULT_GRANT_PENDING_TIMEOUT_SECS, DEFAULT_GRANT_REREQUEST_RATE_LIMIT_SECS,
    MAX_PROCESSES_PER_CONNECTION,
};
