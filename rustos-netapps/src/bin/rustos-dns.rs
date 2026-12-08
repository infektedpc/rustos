//! `rustos-dns` — host demo of the DNS resolver.
//!
//! Runs the resolver against the mock UDP transport with a canned
//! response, so it can be demoed on Linux. This does **no real
//! network I/O** on the host: on RustOS the same `Resolver` runs
//! over `rustos-net`'s UDP socket to the configured DNS server.
//! See the crate README.
//!
//! Usage: `rustos-dns [name]` — e.g. `rustos-dns example.com`

use rustos_netapps::dns::{build_query, parse_response, Resolver, QTYPE_A};
use rustos_netapps::transport::{MockClock, MockUdp};
use std::env;

fn main() {
    let args: Vec<String> = env::args().collect();
    let name = args.get(1).map(|s| s.as_str()).unwrap_or("example.com");
    let mut udp = MockUdp::new();
    // Canned response for example.com -> 93.184.216.34 (TTL 300),
    // built with the crate's own encoder + a compression pointer.
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&0x1000u16.to_be_bytes());
    pkt.extend_from_slice(&0x8180u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&rustos_netapps::dns::encode_name(name));
    pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&[0xC0, 0x0C]);
    pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&300u32.to_be_bytes());
    pkt.extend_from_slice(&4u16.to_be_bytes());
    pkt.extend_from_slice(&[93, 184, 216, 34]);
    udp.queue_reply([8, 8, 8, 8], 53, pkt);
    let mut resolver = Resolver::new([8, 8, 8, 8], MockClock::new());
    match resolver.resolve(&mut udp, name) {
        Ok(ip) => println!("{name} -> {} (mock transport — no real network I/O)", rustos_netapps::ipv4_to_string(ip)),
        Err(e) => eprintln!("rustos-dns: {e}"),
    }
    // Show the wire format of the query that was sent.
    let q = build_query(0x1000, name, QTYPE_A);
    println!("query bytes ({} bytes): {:02x?}", q.len(), q);
    let _ = parse_response;
}
