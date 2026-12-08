//! `rustos-ping` — host demo of the ICMP ping session.
//!
//! Runs the ping logic against the mock ICMP transport (a scripted
//! responder), so it can be demoed on Linux. This does **no real
//! network I/O** on the host: on RustOS the same `PingSession` runs
//! over `rustos-net`'s ICMP layer. See the crate README.
//!
//! Usage: `rustos-ping [IP] [count]` — e.g. `rustos-ping 8.8.8.8 4`

use rustos_netapps::ping::PingSession;
use rustos_netapps::transport::{parse_ipv4, MockClock, MockIcmp};
use std::env;

fn main() {
    let args: Vec<String> = env::args().collect();
    let target = args
        .get(1)
        .and_then(|s| parse_ipv4(s))
        .unwrap_or([8, 8, 8, 8]);
    let count: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(4);
    let mut clock = MockClock::new();
    let mut icmp = MockIcmp::new();
    let mut session = PingSession::new(target, 0x1234, clock);
    println!("PING {} (mock transport — no real network I/O)", rustos_netapps::ipv4_to_string(target));
    for i in 0..count {
        let seq = session.send(&mut icmp, b"rustos-ping").expect("mock send");
        // The mock responder answers immediately; simulate 12 ms + i ms.
        clock.advance(12 + i as u64);
        session.clock = clock;
        icmp.queue_reply(target, 0x1234, seq, b"rustos-ping".to_vec());
        match session.poll(&mut icmp).expect("mock poll") {
            Some(r) => println!("reply from {}: seq={} time={} ms", rustos_netapps::ipv4_to_string(target), r.seq, r.rtt_ms),
            None => println!("no reply for seq={}", seq),
        }
    }
    println!(
        "--- {} ping statistics ---\n{} packets transmitted, {} received, {}% packet loss",
        rustos_netapps::ipv4_to_string(target),
        session.sent,
        session.received,
        session.loss_percent()
    );
}
