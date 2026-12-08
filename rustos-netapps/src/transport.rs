//! Transport seam — the boundary between these apps and `rustos-net`.
//!
//! `rustos-net` (UDP/TCP/ICMP over `rustos-nic`) is being built in
//! parallel and was not present when this crate was written, so the
//! traits below are defined here, deliberately minimal, and documented
//! as the seam: when `rustos-net` lands, it implements these traits
//! (or thin adapters over its own socket types) and the apps in this
//! crate run unchanged on the real stack. The mock implementations in
//! this module are what the unit tests and the host CLIs run against.
//!
//! Addresses are `[u8; 4]` (IPv4, network byte order) in all core
//! logic so the DHCP/DNS/ping/HTTP code is `no_std`-usable; only the
//! host binaries convert to/from dotted-quad strings.

/// An IPv4 address as four octets in network byte order.
pub type Ipv4 = [u8; 4];

/// Format an IPv4 address as dotted quad. `no_std`-friendly (core only).
pub fn ipv4_to_string(ip: Ipv4) -> heapless_string::HeaplessString {
    heapless_string::HeaplessString::from_ip(ip)
}

/// Minimal string type for core-only formatting (avoids `alloc`).
pub mod heapless_string {
    /// A fixed 16-byte buffer holding a dotted-quad string (+ NUL room).
    pub struct HeaplessString {
        pub buf: [u8; 16],
        pub len: usize,
    }

    impl HeaplessString {
        pub fn from_ip(ip: [u8; 4]) -> Self {
            let mut s = Self { buf: [0; 16], len: 0 };
            let mut first = true;
            for octet in ip {
                if !first {
                    s.push(b'.');
                }
                first = false;
                let mut tmp = [0u8; 3];
                let mut n = octet;
                let mut digits = 0usize;
                if n == 0 {
                    tmp[0] = b'0';
                    digits = 1;
                } else {
                    let mut rev = [0u8; 3];
                    let mut r = 0usize;
                    while n > 0 {
                        rev[r] = b'0' + (n % 10);
                        n /= 10;
                        r += 1;
                    }
                    while r > 0 {
                        r -= 1;
                        tmp[digits] = rev[r];
                        digits += 1;
                    }
                }
                for d in &tmp[..digits] {
                    s.push(*d);
                }
            }
            s
        }

        fn push(&mut self, b: u8) {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
    }

    impl core::fmt::Display for HeaplessString {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            let s = core::str::from_utf8(&self.buf[..self.len]).unwrap_or("?");
            f.write_str(s)
        }
    }

    impl core::fmt::Debug for HeaplessString {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "{}", self)
        }
    }
}

/// Parse a dotted-quad string into an IPv4 address.
pub fn parse_ipv4(s: &str) -> Option<Ipv4> {
    let mut out = [0u8; 4];
    let mut part = 0usize;
    let mut val: u32 = 0;
    let mut digits = 0usize;
    for c in s.chars() {
        match c {
            '.' => {
                if part >= 3 || digits == 0 || val > 255 {
                    return None;
                }
                out[part] = val as u8;
                part += 1;
                val = 0;
                digits = 0;
            }
            '0'..='9' => {
                val = val * 10 + (c as u32 - '0' as u32);
                digits += 1;
                if val > 255 || digits > 3 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if part != 3 || digits == 0 {
        return None;
    }
    out[3] = val as u8;
    Some(out)
}

/// A monotonic clock in milliseconds, injectable for tests.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

/// UDP datagram transport. `rustos-net`'s UDP socket implements this.
pub trait UdpTransport {
    /// Send `data` to `dst_ip:dst_port` from `src_port`. Returns bytes sent.
    fn send_to(&mut self, dst_ip: Ipv4, dst_port: u16, src_port: u16, data: &[u8]) -> Result<usize, &'static str>;
    /// Receive one datagram, if any is queued. Returns (src_ip, src_port, len).
    fn recv_from(&mut self, buf: &mut [u8]) -> Result<Option<(Ipv4, u16, usize)>, &'static str>;
}

/// TCP byte-stream transport. `rustos-net`'s TCP socket implements this.
pub trait TcpTransport {
    fn connect(&mut self, dst_ip: Ipv4, dst_port: u16) -> Result<(), &'static str>;
    fn send(&mut self, data: &[u8]) -> Result<usize, &'static str>;
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, &'static str>;
    fn close(&mut self);
    fn is_connected(&self) -> bool;
}

/// ICMP transport (raw echo). `rustos-net`'s ICMP layer implements this.
pub trait IcmpTransport {
    fn send_echo(&mut self, dst_ip: Ipv4, id: u16, seq: u16, payload: &[u8]) -> Result<(), &'static str>;
    /// Receive one ICMP reply, if any. Returns (src_ip, id, seq, payload_len).
    fn recv_reply(&mut self, buf: &mut [u8]) -> Result<Option<(Ipv4, u16, u16, usize)>, &'static str>;
}

/// A mock UDP transport backed by a scripted reply queue (host tests / CLIs).
#[derive(Default)]
pub struct MockUdp {
    /// Datagrams the mock will deliver, in order: (src_ip, src_port, bytes).
    pub replies: std::collections::VecDeque<(Ipv4, u16, Vec<u8>)>,
    /// Datagrams sent through the mock, in order: (dst_ip, dst_port, src_port, bytes).
    pub sent: Vec<(Ipv4, u16, u16, Vec<u8>)>,
}

impl MockUdp {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn queue_reply(&mut self, src_ip: Ipv4, src_port: u16, data: Vec<u8>) {
        self.replies.push_back((src_ip, src_port, data));
    }
}

impl UdpTransport for MockUdp {
    fn send_to(&mut self, dst_ip: Ipv4, dst_port: u16, src_port: u16, data: &[u8]) -> Result<usize, &'static str> {
        self.sent.push((dst_ip, dst_port, src_port, data.to_vec()));
        Ok(data.len())
    }
    fn recv_from(&mut self, buf: &mut [u8]) -> Result<Option<(Ipv4, u16, usize)>, &'static str> {
        match self.replies.pop_front() {
            None => Ok(None),
            Some((ip, port, data)) => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(Some((ip, port, n)))
            }
        }
    }
}

/// A mock TCP transport: `connect` succeeds, `send` records, `recv`
/// drains a scripted byte stream.
#[derive(Default)]
pub struct MockTcp {
    pub connected_to: Option<(Ipv4, u16)>,
    pub sent: Vec<u8>,
    pub recv_queue: std::collections::VecDeque<u8>,
    pub closed: bool,
}

impl MockTcp {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn queue_bytes(&mut self, data: &[u8]) {
        self.recv_queue.extend(data.iter().copied());
    }
}

impl TcpTransport for MockTcp {
    fn connect(&mut self, dst_ip: Ipv4, dst_port: u16) -> Result<(), &'static str> {
        self.connected_to = Some((dst_ip, dst_port));
        self.closed = false;
        Ok(())
    }
    fn send(&mut self, data: &[u8]) -> Result<usize, &'static str> {
        if self.connected_to.is_none() {
            return Err("not connected");
        }
        self.sent.extend_from_slice(data);
        Ok(data.len())
    }
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
        let mut n = 0;
        while n < buf.len() {
            match self.recv_queue.pop_front() {
                Some(b) => {
                    buf[n] = b;
                    n += 1;
                }
                None => break,
            }
        }
        Ok(n)
    }
    fn close(&mut self) {
        self.closed = true;
        self.connected_to = None;
    }
    fn is_connected(&self) -> bool {
        self.connected_to.is_some()
    }
}

/// A mock ICMP transport with a scripted reply queue.
#[derive(Default)]
pub struct MockIcmp {
    pub replies: std::collections::VecDeque<(Ipv4, u16, u16, Vec<u8>)>,
    pub sent: Vec<(Ipv4, u16, u16, Vec<u8>)>,
}

impl MockIcmp {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn queue_reply(&mut self, src_ip: Ipv4, id: u16, seq: u16, payload: Vec<u8>) {
        self.replies.push_back((src_ip, id, seq, payload));
    }
}

impl IcmpTransport for MockIcmp {
    fn send_echo(&mut self, dst_ip: Ipv4, id: u16, seq: u16, payload: &[u8]) -> Result<(), &'static str> {
        self.sent.push((dst_ip, id, seq, payload.to_vec()));
        Ok(())
    }
    fn recv_reply(&mut self, buf: &mut [u8]) -> Result<Option<(Ipv4, u16, u16, usize)>, &'static str> {
        match self.replies.pop_front() {
            None => Ok(None),
            Some((ip, id, seq, data)) => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(Some((ip, id, seq, n)))
            }
        }
    }
}

/// A controllable clock for tests: time only moves when `advance` is called.
#[derive(Default, Clone, Copy)]
pub struct MockClock {
    pub now: u64,
}

impl MockClock {
    pub fn new() -> Self {
        Self { now: 0 }
    }
    pub fn advance(&mut self, ms: u64) {
        self.now += ms;
    }
}

impl Clock for MockClock {
    fn now_ms(&self) -> u64 {
        self.now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_format_and_parse_roundtrip() {
        assert_eq!(ipv4_to_string([192, 168, 1, 1]).to_string(), "192.168.1.1");
        assert_eq!(ipv4_to_string([0, 0, 0, 0]).to_string(), "0.0.0.0");
        assert_eq!(ipv4_to_string([255, 255, 255, 255]).to_string(), "255.255.255.255");
        assert_eq!(parse_ipv4("10.0.0.2"), Some([10, 0, 0, 2]));
        assert_eq!(parse_ipv4("256.0.0.1"), None);
        assert_eq!(parse_ipv4("1.2.3"), None);
        assert_eq!(parse_ipv4("1.2.3.4.5"), None);
        assert_eq!(parse_ipv4("a.b.c.d"), None);
        assert_eq!(parse_ipv4(""), None);
    }

    #[test]
    fn mock_udp_records_and_delivers() {
        let mut m = MockUdp::new();
        m.queue_reply([1, 2, 3, 4], 67, vec![1, 2, 3]);
        assert_eq!(m.send_to([8, 8, 8, 8], 53, 1234, b"hi").unwrap(), 2);
        assert_eq!(m.sent.len(), 1);
        let mut buf = [0u8; 16];
        let r = m.recv_from(&mut buf).unwrap().unwrap();
        assert_eq!(r, ([1, 2, 3, 4], 67, 3));
        assert!(m.recv_from(&mut buf).unwrap().is_none());
    }

    #[test]
    fn mock_tcp_roundtrip() {
        let mut m = MockTcp::new();
        assert!(m.send(b"x").is_err());
        m.connect([93, 184, 216, 34], 80).unwrap();
        assert!(m.is_connected());
        m.queue_bytes(b"HTTP/1.1 200 OK\r\n\r\n");
        assert_eq!(m.send(b"GET /").unwrap(), 5);
        let mut buf = [0u8; 32];
        let n = m.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"HTTP/1.1 200 OK\r\n\r\n");
        m.close();
        assert!(!m.is_connected());
    }

    #[test]
    fn mock_clock_advances_only_when_told() {
        let mut c = MockClock::new();
        assert_eq!(c.now_ms(), 0);
        c.advance(250);
        assert_eq!(c.now_ms(), 250);
    }
}
