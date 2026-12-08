//! DNS resolver (RFC 1035) — query building, response parsing,
//! name compression, and a TTL cache.
//!
//! Wire format of a query:
//!
//! ```text
//! ID(2) flags(2) QDCOUNT(2) ANCOUNT(2) NSCOUNT(2) ARCOUNT(2)
//! QNAME (labels, 0-terminated) QTYPE(2) QCLASS(2, IN=1)
//! ```
//!
//! Answers may use compression pointers (top two bits `11`, 14-bit
//! offset into the message). No DNSSEC, no DNS-over-TLS (see README).

use crate::transport::{Clock, Ipv4, UdpTransport};

pub const DNS_PORT: u16 = 53;
pub const QTYPE_A: u16 = 1;
pub const QTYPE_AAAA: u16 = 28;
pub const QTYPE_CNAME: u16 = 5;

/// One parsed answer record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsAnswer {
    pub name: String,
    pub qtype: u16,
    pub ttl: u32,
    /// A-record address, if `qtype == QTYPE_A`.
    pub address: Option<Ipv4>,
    /// AAAA address bytes, if `qtype == QTYPE_AAAA`.
    pub address_v6: Option<[u8; 16]>,
    /// CNAME target, if `qtype == QTYPE_CNAME`.
    pub cname: Option<String>,
}

/// A parsed DNS response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DnsResponse {
    pub id: u16,
    pub is_response: bool,
    pub rcode: u8,
    pub answers: Vec<DnsAnswer>,
}

/// Encode `www.example.com` as DNS labels: `3www7example3com0`.
pub fn encode_name(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.split('.') {
        if label.is_empty() {
            continue;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out
}

/// Build a standard recursive query for `name` / `qtype`.
pub fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(32);
    pkt.extend_from_slice(&id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD set
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&encode_name(name));
    pkt.extend_from_slice(&qtype.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
    pkt
}

/// Decode a (possibly compressed) domain name starting at `offset`.
/// Returns (name, offset just past the name in the original stream).
/// Follows compression pointers; guards against pointer loops.
pub fn decode_name(msg: &[u8], mut offset: usize) -> Result<(String, usize), &'static str> {
    let mut name = String::new();
    let mut next = offset;
    let mut jumped = false;
    let mut jumps = 0usize;
    loop {
        if offset >= msg.len() {
            return Err("name overruns message");
        }
        let len = msg[offset];
        if len == 0 {
            if !jumped {
                next = offset + 1;
            }
            break;
        }
        if len & 0xC0 == 0xC0 {
            // Compression pointer: 14-bit offset.
            if offset + 1 >= msg.len() {
                return Err("truncated compression pointer");
            }
            let target = (((len & 0x3F) as usize) << 8) | msg[offset + 1] as usize;
            if !jumped {
                next = offset + 2;
            }
            jumped = true;
            jumps += 1;
            if jumps > 8 {
                return Err("too many compression jumps");
            }
            offset = target;
            continue;
        }
        if len & 0xC0 != 0 {
            return Err("bad label length");
        }
        let len = len as usize;
        if offset + 1 + len > msg.len() {
            return Err("label overruns message");
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(core::str::from_utf8(&msg[offset + 1..offset + 1 + len]).map_err(|_| "name is not UTF-8")?);
        offset += 1 + len;
    }
    Ok((name, next))
}

/// Parse a full DNS response message.
pub fn parse_response(msg: &[u8]) -> Result<DnsResponse, &'static str> {
    if msg.len() < 12 {
        return Err("message too short for DNS header");
    }
    let id = u16::from_be_bytes([msg[0], msg[1]]);
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    let mut resp = DnsResponse {
        id,
        is_response: flags & 0x8000 != 0,
        rcode: (flags & 0x000F) as u8,
        answers: Vec::new(),
    };
    if !resp.is_response {
        return Err("not a response");
    }
    let mut off = 12usize;
    // Skip questions.
    for _ in 0..qd {
        let (_, next) = decode_name(msg, off)?;
        off = next;
        if off + 4 > msg.len() {
            return Err("truncated question");
        }
        off += 4; // QTYPE + QCLASS
    }
    // Parse answers.
    for _ in 0..an {
        let (name, next) = decode_name(msg, off)?;
        off = next;
        if off + 10 > msg.len() {
            return Err("truncated answer header");
        }
        let qtype = u16::from_be_bytes([msg[off], msg[off + 1]]);
        let _class = u16::from_be_bytes([msg[off + 2], msg[off + 3]]);
        let ttl = u32::from_be_bytes([msg[off + 4], msg[off + 5], msg[off + 6], msg[off + 7]]);
        let rdlen = u16::from_be_bytes([msg[off + 8], msg[off + 9]]) as usize;
        off += 10;
        if off + rdlen > msg.len() {
            return Err("RDATA overruns message");
        }
        let rdata = &msg[off..off + rdlen];
        let mut ans = DnsAnswer {
            name,
            qtype,
            ttl,
            address: None,
            address_v6: None,
            cname: None,
        };
        match qtype {
            QTYPE_A if rdlen == 4 => ans.address = Some(rdata.try_into().unwrap()),
            QTYPE_AAAA if rdlen == 16 => ans.address_v6 = Some(rdata.try_into().unwrap()),
            QTYPE_CNAME => {
                let (target, _) = decode_name(msg, off)?;
                ans.cname = Some(target);
            }
            _ => {}
        }
        resp.answers.push(ans);
        off += rdlen;
    }
    Ok(resp)
}

/// A cached answer with an absolute expiry (ms on the caller's clock).
#[derive(Debug, Clone)]
struct CacheEntry {
    address: Ipv4,
    expires_at_ms: u64,
}

/// A DNS resolver: query building + response parsing + TTL cache.
/// Transport-agnostic over [`UdpTransport`]; the clock is injected
/// so TTL expiry is testable.
pub struct Resolver<C: Clock> {
    pub server: Ipv4,
    pub clock: C,
    cache: std::collections::HashMap<String, CacheEntry>,
    next_id: u16,
}

impl<C: Clock> Resolver<C> {
    pub fn new(server: Ipv4, clock: C) -> Self {
        Self {
            server,
            clock,
            cache: std::collections::HashMap::new(),
            next_id: 0x1000,
        }
    }

    /// Resolve `name` to an IPv4 address, using the cache first.
    /// Returns `Err` if no A record arrives.
    pub fn resolve<T: UdpTransport>(&mut self, udp: &mut T, name: &str) -> Result<Ipv4, &'static str> {
        if let Some(entry) = self.cache.get(name) {
            if self.clock.now_ms() < entry.expires_at_ms {
                return Ok(entry.address);
            }
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let query = build_query(id, name, QTYPE_A);
        udp.send_to(self.server, DNS_PORT, 0, &query)?;
        let mut buf = [0u8; 2048];
        let (_ip, _port, n) = udp
            .recv_from(&mut buf)?
            .ok_or("no DNS reply")?;
        let resp = parse_response(&buf[..n])?;
        if resp.id != id {
            return Err("DNS reply id mismatch");
        }
        if resp.rcode != 0 {
            return Err("DNS error (rcode != 0)");
        }
        for ans in &resp.answers {
            if ans.qtype == QTYPE_A {
                if let Some(addr) = ans.address {
                    let ttl_ms = ans.ttl as u64 * 1000;
                    self.cache.insert(
                        name.to_string(),
                        CacheEntry {
                            address: addr,
                            expires_at_ms: self.clock.now_ms() + ttl_ms,
                        },
                    );
                    return Ok(addr);
                }
            }
        }
        Err("no A record in DNS reply")
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{MockClock, MockUdp};

    /// A canned response for example.com -> 93.184.216.34, TTL 300.
    /// The answer NAME is a compression pointer to offset 12 (the QNAME).
    fn canned_response(id: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&id.to_be_bytes());
        pkt.extend_from_slice(&0x8180u16.to_be_bytes()); // response, no error
        pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
        pkt.extend_from_slice(&1u16.to_be_bytes()); // ANCOUNT
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&encode_name("example.com"));
        pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&[0xC0, 0x0C]); // pointer to QNAME
        pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&300u32.to_be_bytes()); // TTL
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&[93, 184, 216, 34]);
        pkt
    }

    #[test]
    fn name_encoding() {
        assert_eq!(encode_name("www.example.com"), vec![3, b'w', b'w', b'w', 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0]);
        assert_eq!(encode_name("example.com"), vec![7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0]);
    }

    #[test]
    fn query_shape() {
        let q = build_query(0x1234, "example.com", QTYPE_A);
        assert_eq!(&q[0..2], &0x1234u16.to_be_bytes());
        assert_eq!(&q[2..4], &0x0100u16.to_be_bytes()); // RD
        assert_eq!(&q[4..6], &1u16.to_be_bytes()); // QDCOUNT
        assert_eq!(&q[12..], &[7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0, 0, 1, 0, 1]);
    }

    #[test]
    fn response_with_compression_parses() {
        let resp = parse_response(&canned_response(0x1234)).unwrap();
        assert_eq!(resp.id, 0x1234);
        assert!(resp.is_response);
        assert_eq!(resp.rcode, 0);
        assert_eq!(resp.answers.len(), 1);
        let a = &resp.answers[0];
        assert_eq!(a.name, "example.com");
        assert_eq!(a.qtype, QTYPE_A);
        assert_eq!(a.ttl, 300);
        assert_eq!(a.address, Some([93, 184, 216, 34]));
    }

    #[test]
    fn decode_name_rejects_pointer_loop() {
        // Pointer to itself at offset 0.
        let msg = vec![0xC0, 0x00];
        assert!(decode_name(&msg, 0).is_err());
        assert!(parse_response(&[0u8; 5]).is_err());
    }

    #[test]
    fn resolver_uses_cache_until_ttl_expires() {
        let mut udp = MockUdp::new();
        let mut clock = MockClock::new();
        let mut r = Resolver::new([8, 8, 8, 8], clock);
        udp.queue_reply([8, 8, 8, 8], 53, canned_response(0x1000));
        assert_eq!(r.resolve(&mut udp, "example.com").unwrap(), [93, 184, 216, 34]);
        assert_eq!(r.cache_len(), 1);
        assert_eq!(udp.sent.len(), 1);
        // Within TTL: cache hit, no new packet.
        clock.advance(100_000);
        r.clock = clock;
        assert_eq!(r.resolve(&mut udp, "example.com").unwrap(), [93, 184, 216, 34]);
        assert_eq!(udp.sent.len(), 1);
        // Past TTL (300s): re-queries.
        clock.advance(300_000);
        r.clock = clock;
        udp.queue_reply([8, 8, 8, 8], 53, canned_response(0x1001));
        assert_eq!(r.resolve(&mut udp, "example.com").unwrap(), [93, 184, 216, 34]);
        assert_eq!(udp.sent.len(), 2);
    }

    #[test]
    fn resolver_rejects_wrong_id_and_empty_answers() {
        let mut udp = MockUdp::new();
        let clock = MockClock::new();
        let mut r = Resolver::new([8, 8, 8, 8], clock);
        udp.queue_reply([8, 8, 8, 8], 53, canned_response(0x9999));
        assert!(r.resolve(&mut udp, "example.com").is_err());
        // No reply at all.
        let mut r2 = Resolver::new([8, 8, 8, 8], MockClock::new());
        let mut udp2 = MockUdp::new();
        assert!(r2.resolve(&mut udp2, "example.com").is_err());
    }
}
