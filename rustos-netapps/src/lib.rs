//! `rustos-netapps` — network applications for RustOS.
//!
//! DHCP client, DNS resolver, ICMP ping, and a minimal HTTP/1.1
//! client, all sitting on top of `rustos-net` (UDP/TCP/ICMP) and
//! `rustos-nic` (Ethernet drivers). The transport seam is
//! [`transport`]: the traits there are what `rustos-net` implements;
//! the mocks there are what the tests and host CLIs run against.
//!
//! Syscall numbers used by userspace networking (when these apps run
//! as RustOS processes) match `rustos-shell` / `rustos-process`:
//! `read = 0`, `write = 1`, `open = 2`, `close = 3`, `yield = 24`,
//! `exit = 60`. Networking itself goes through socket syscalls that
//! the kernel does not define yet — see the README.

pub mod dhcp;
pub mod dns;
pub mod http;
pub mod ping;
pub mod transport;

pub use transport::{ipv4_to_string, parse_ipv4, Ipv4};
