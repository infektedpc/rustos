//! ICMP echo — `ping` (RFC 792).
//!
//! Echo request: type 8, code 0. Echo reply: type 0, code 0.
//! Header: type(1) code(1) checksum(2) identifier(2) sequence(2),
//! then arbitrary payload. The checksum is the standard Internet
//! checksum (one's-complement sum) over header + payload.

use crate::transport::{Clock, IcmpTransport, Ipv4};

pub const ICMP_ECHO_REQUEST: u8 = 8;
pub const ICMP_ECHO_REPLY: u8 = 0;

/// Internet checksum (RFC 1071). `no_std`-friendly.
pub fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Build an ICMP echo request packet (id, seq, payload).
pub fn build_echo_request(id: u16, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(8 + payload.len());
    pkt.push(ICMP_ECHO_REQUEST);
    pkt.push(0);
    pkt.extend_from_slice(&[0, 0]); // checksum placeholder
    pkt.extend_from_slice(&id.to_be_bytes());
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(payload);
    let c = checksum(&pkt);
    pkt[2..4].copy_from_slice(&c.to_be_bytes());
    pkt
}

/// A parsed ICMP echo reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EchoReply {
    pub id: u16,
    pub seq: u16,
    pub payload_len: usize,
}

/// Parse an ICMP packet; returns the reply if it is a valid echo
/// reply for `expected_id`, otherwise `None` (wrong type/id, or a
/// bad checksum — bad packets are dropped, not errors).
pub fn parse_echo_reply(pkt: &[u8], expected_id: u16) -> Option<EchoReply> {
    if pkt.len() < 8 {
        return None;
    }
    if pkt[0] != ICMP_ECHO_REPLY || pkt[1] != 0 {
        return None;
    }
    if checksum(pkt) != 0 {
        return None;
    }
    let id = u16::from_be_bytes([pkt[4], pkt[5]]);
    if id != expected_id {
        return None;
    }
    Some(EchoReply {
        id,
        seq: u16::from_be_bytes([pkt[6], pkt[7]]),
        payload_len: pkt.len() - 8,
    })
}

/// One ping round-trip result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingResult {
    pub seq: u16,
    /// Round-trip time in milliseconds.
    pub rtt_ms: u64,
}

/// A ping session: sends echo requests, matches replies, measures RTT.
/// The clock is injected so RTT is testable without real time.
pub struct PingSession<C: Clock> {
    pub target: Ipv4,
    pub id: u16,
    pub next_seq: u16,
    pub clock: C,
    sent_at_ms: [Option<u64>; 256],
    pub sent: u32,
    pub received: u32,
}

impl<C: Clock> PingSession<C> {
    pub fn new(target: Ipv4, id: u16, clock: C) -> Self {
        Self {
            target,
            id,
            next_seq: 0,
            clock,
            sent_at_ms: [None; 256],
            sent: 0,
            received: 0,
        }
    }

    /// Send one echo request. Returns the sequence number used.
    pub fn send<T: IcmpTransport>(&mut self, icmp: &mut T, payload: &[u8]) -> Result<u16, &'static str> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        icmp.send_echo(self.target, self.id, seq, payload)?;
        self.sent_at_ms[(seq % 256) as usize] = Some(self.clock.now_ms());
        self.sent += 1;
        Ok(seq)
    }

    /// Check for a reply. Returns the RTT if a matching reply arrived.
    pub fn poll<T: IcmpTransport>(&mut self, icmp: &mut T) -> Result<Option<PingResult>, &'static str> {
        let mut buf = [0u8; 512];
        if let Some((_ip, id, seq, _n)) = icmp.recv_reply(&mut buf)? {
            // Re-parse from the raw packet is the transport's job in the
            // real stack; the mock hands us the fields, so verify id/seq
            // against what we sent and compute RTT from the send time.
            if id != self.id {
                return Ok(None);
            }
            if let Some(sent_at) = self.sent_at_ms[(seq % 256) as usize] {
                self.received += 1;
                return Ok(Some(PingResult {
                    seq,
                    rtt_ms: self.clock.now_ms().saturating_sub(sent_at),
                }));
            }
        }
        Ok(None)
    }

    pub fn loss_percent(&self) -> u32 {
        if self.sent == 0 {
            0
        } else {
            (self.sent - self.received) * 100 / self.sent
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{MockClock, MockIcmp};

    #[test]
    fn checksum_known_vectors() {
        assert_eq!(checksum(&[]), 0xFFFF);
        // Echo request header for id=1 seq=1, empty payload, checksum 0:
        // type 8, code 0, cksum 0, id 1, seq 1 -> sum 0x0800+0x0001+0x0001
        // = 0x0802, complement = 0xF7FD.
        assert_eq!(checksum(&[8, 0, 0, 0, 0, 1, 0, 1]), 0xF7FD);
    }

    #[test]
    fn echo_request_shape_and_reply_parse() {
        let pkt = build_echo_request(0x1234, 7, b"hello");
        assert_eq!(pkt[0], ICMP_ECHO_REQUEST);
        assert_eq!(pkt[1], 0);
        assert_eq!(checksum(&pkt), 0); // a well-formed packet checksums to 0
        assert_eq!(&pkt[4..6], &0x1234u16.to_be_bytes());
        assert_eq!(&pkt[6..8], &7u16.to_be_bytes());
        assert_eq!(&pkt[8..], b"hello");
        // A reply is the same packet with type 0 and a fresh checksum.
        let mut reply = pkt.clone();
        reply[0] = ICMP_ECHO_REPLY;
        reply[2..4].copy_from_slice(&[0, 0]);
        let c = checksum(&reply);
        reply[2..4].copy_from_slice(&c.to_be_bytes());
        let parsed = parse_echo_reply(&reply, 0x1234).unwrap();
        assert_eq!(parsed, EchoReply { id: 0x1234, seq: 7, payload_len: 5 });
        // Wrong id, wrong type, bad checksum, too short: all None.
        assert!(parse_echo_reply(&reply, 0x9999).is_none());
        let mut bad = reply.clone();
        bad[0] = ICMP_ECHO_REQUEST;
        assert!(parse_echo_reply(&bad, 0x1234).is_none());
        let mut corrupt = reply.clone();
        corrupt[8] ^= 0xFF;
        assert!(parse_echo_reply(&corrupt, 0x1234).is_none());
        assert!(parse_echo_reply(&[0u8; 4], 0x1234).is_none());
    }

    #[test]
    fn session_rtt_and_loss() {
        let mut clock = MockClock::new();
        let mut icmp = MockIcmp::new();
        let mut session = PingSession::new([8, 8, 8, 8], 0x42, clock);
        let seq = session.send(&mut icmp, b"ping").unwrap();
        assert_eq!(seq, 0);
        assert_eq!(session.sent, 1);
        assert_eq!(icmp.sent.len(), 1);
        // 42 ms later the reply arrives.
        clock.advance(42);
        session.clock = clock;
        icmp.queue_reply([8, 8, 8, 8], 0x42, 0, b"ping".to_vec());
        let r = session.poll(&mut icmp).unwrap().unwrap();
        assert_eq!(r, PingResult { seq: 0, rtt_ms: 42 });
        assert_eq!(session.loss_percent(), 0);
        // A second request with no reply: 50% loss.
        session.send(&mut icmp, b"ping").unwrap();
        assert!(session.poll(&mut icmp).unwrap().is_none());
        assert_eq!(session.loss_percent(), 50);
    }

    #[test]
    fn reply_with_wrong_id_is_ignored() {
        let mut icmp = MockIcmp::new();
        let mut session = PingSession::new([1, 1, 1, 1], 7, MockClock::new());
        session.send(&mut icmp, b"x").unwrap();
        icmp.queue_reply([1, 1, 1, 1], 99, 0, b"x".to_vec());
        assert!(session.poll(&mut icmp).unwrap().is_none());
        assert_eq!(session.received, 0);
    }
}
