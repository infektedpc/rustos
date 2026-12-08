//! DHCPv4 client (RFC 2131) — state machine + option parsing.
//!
//! Wire format (fixed 236-byte header + magic cookie + options):
//!
//! ```text
//!  0  op(1) htype(1) hlen(1) hops(1)   xid(4)  secs(2) flags(2)
//!  8  ciaddr(4) yiaddr(4) siaddr(4) giaddr(4)
//! 24  chaddr(16) sname(64) file(128)  cookie(4) = 99,130,83,99
//! 240 options... 255 (end)
//! ```
//!
//! Options used here: 53 message type, 1 subnet mask, 3 router,
//! 6 DNS servers, 51 lease time, 54 server identifier, 50 requested
//! address, 55 parameter-request list. No DHCPv6 (see README).

use crate::transport::{Ipv4, UdpTransport};

pub const DHCP_SERVER_PORT: u16 = 67;
pub const DHCP_CLIENT_PORT: u16 = 68;
pub const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];

/// DHCP message types (option 53).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DhcpMessageType {
    Discover,
    Offer,
    Request,
    Decline,
    Ack,
    Nak,
    Release,
    Inform,
    Unknown(u8),
}

impl DhcpMessageType {
    pub fn code(self) -> u8 {
        match self {
            Self::Discover => 1,
            Self::Offer => 2,
            Self::Request => 3,
            Self::Decline => 4,
            Self::Ack => 5,
            Self::Nak => 6,
            Self::Release => 7,
            Self::Inform => 8,
            Self::Unknown(v) => v,
        }
    }
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Discover,
            2 => Self::Offer,
            3 => Self::Request,
            4 => Self::Decline,
            5 => Self::Ack,
            6 => Self::Nak,
            7 => Self::Release,
            8 => Self::Inform,
            other => Self::Unknown(other),
        }
    }
}

/// A parsed DHCP message: the fields the client cares about.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DhcpMessage {
    pub xid: u32,
    pub msg_type: Option<DhcpMessageType>,
    /// `yiaddr` — the address being offered / assigned to us.
    pub your_ip: Ipv4,
    /// `siaddr` — the server's address.
    pub server_ip: Ipv4,
    pub subnet_mask: Option<Ipv4>,
    pub router: Option<Ipv4>,
    pub dns_servers: Vec<Ipv4>,
    /// Lease time in seconds (option 51).
    pub lease_time_secs: Option<u32>,
    pub server_id: Option<Ipv4>,
    pub requested_ip: Option<Ipv4>,
}

/// The lease the client ends up with after a successful exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DhcpLease {
    pub ip: Ipv4,
    pub subnet_mask: Ipv4,
    pub router: Ipv4,
    pub dns_server: Ipv4,
    pub lease_time_secs: u32,
    /// Absolute expiry in ms on the caller's clock (0 = no clock).
    pub expires_at_ms: u64,
}

impl DhcpLease {
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms != 0 && now_ms >= self.expires_at_ms
    }
}

/// Client state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DhcpState {
    /// Nothing sent yet.
    Idle,
    /// Discover sent, waiting for an Offer.
    Discovering,
    /// Request sent, waiting for an Ack/Nak.
    Requesting,
    /// Lease held.
    Bound,
    /// Lease expired / Nak received; restart from Discover.
    Failed,
}

/// A DHCPv4 client. Transport-agnostic: it talks UDP through
/// [`UdpTransport`] (real `rustos-net` socket, or [`MockUdp`]).
pub struct DhcpClient {
    pub state: DhcpState,
    pub xid: u32,
    pub mac: [u8; 6],
    pub offered_ip: Option<Ipv4>,
    pub server_id: Option<Ipv4>,
    pub lease: Option<DhcpLease>,
}

impl DhcpClient {
    pub fn new(mac: [u8; 6], xid: u32) -> Self {
        Self {
            state: DhcpState::Idle,
            xid,
            mac,
            offered_ip: None,
            server_id: None,
            lease: None,
        }
    }

    /// Build + send a Discover (broadcast, port 67 from port 68).
    pub fn discover<T: UdpTransport>(&mut self, udp: &mut T) -> Result<usize, &'static str> {
        let pkt = build_discover(self.xid, self.mac);
        let n = udp.send_to([255, 255, 255, 255], DHCP_SERVER_PORT, DHCP_CLIENT_PORT, &pkt)?;
        self.state = DhcpState::Discovering;
        Ok(n)
    }

    /// Build + send a Request for `ip` from `server_id`.
    pub fn request<T: UdpTransport>(&mut self, udp: &mut T, ip: Ipv4, server_id: Ipv4) -> Result<usize, &'static str> {
        let pkt = build_request(self.xid, self.mac, ip, server_id);
        let n = udp.send_to([255, 255, 255, 255], DHCP_SERVER_PORT, DHCP_CLIENT_PORT, &pkt)?;
        self.state = DhcpState::Requesting;
        self.offered_ip = Some(ip);
        self.server_id = Some(server_id);
        Ok(n)
    }

    /// Feed one received datagram into the state machine. Returns the
    /// lease once an Ack completes the exchange, otherwise `None`.
    /// `now_ms` is the caller's monotonic clock (0 if unavailable).
    pub fn on_packet(&mut self, data: &[u8], now_ms: u64) -> Result<Option<DhcpLease>, &'static str> {
        let msg = parse_message(data)?;
        if msg.xid != self.xid {
            return Ok(None); // not our transaction
        }
        match (self.state, msg.msg_type) {
            (DhcpState::Discovering, Some(DhcpMessageType::Offer)) => {
                self.offered_ip = Some(msg.your_ip);
                self.server_id = msg.server_id.or(Some(msg.server_ip));
                // Caller (or `run_exchange`) sends the Request next.
                Ok(None)
            }
            (DhcpState::Requesting, Some(DhcpMessageType::Ack)) => {
                let lease = DhcpLease {
                    ip: msg.your_ip,
                    subnet_mask: msg.subnet_mask.unwrap_or([255, 255, 255, 0]),
                    router: msg.router.unwrap_or([0, 0, 0, 0]),
                    dns_server: msg.dns_servers.first().copied().unwrap_or([0, 0, 0, 0]),
                    lease_time_secs: msg.lease_time_secs.unwrap_or(3600),
                    expires_at_ms: if now_ms == 0 {
                        0
                    } else {
                        now_ms + msg.lease_time_secs.unwrap_or(3600) as u64 * 1000
                    },
                };
                self.lease = Some(lease);
                self.state = DhcpState::Bound;
                Ok(Some(lease))
            }
            (DhcpState::Requesting, Some(DhcpMessageType::Nak)) => {
                self.state = DhcpState::Failed;
                self.offered_ip = None;
                self.server_id = None;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Drive one step: if a datagram is waiting, feed it to the state
    /// machine; if we just got an Offer, send the Request.
    /// Returns the lease when bound.
    pub fn poll<T: UdpTransport>(&mut self, udp: &mut T, now_ms: u64) -> Result<Option<DhcpLease>, &'static str> {
        let mut buf = [0u8; 1024];
        if let Some((_ip, _port, n)) = udp.recv_from(&mut buf)? {
            let before_offer = self.offered_ip;
            let lease = self.on_packet(&buf[..n], now_ms)?;
            if lease.is_some() {
                return Ok(lease);
            }
            // Offer arrived in this packet: send the Request now.
            if self.state == DhcpState::Discovering && self.offered_ip.is_some() && self.offered_ip != before_offer {
                if let (Some(ip), Some(srv)) = (self.offered_ip, self.server_id) {
                    self.request(udp, ip, srv)?;
                }
            }
        }
        Ok(None)
    }
}

/// Build a DHCP Discover packet.
pub fn build_discover(xid: u32, mac: [u8; 6]) -> Vec<u8> {
    build_message(xid, mac, DhcpMessageType::Discover, None, None)
}

/// Build a DHCP Request packet for `ip` from `server_id`.
pub fn build_request(xid: u32, mac: [u8; 6], ip: Ipv4, server_id: Ipv4) -> Vec<u8> {
    build_message(xid, mac, DhcpMessageType::Request, Some(ip), Some(server_id))
}

fn build_message(xid: u32, mac: [u8; 6], msg_type: DhcpMessageType, req_ip: Option<Ipv4>, server_id: Option<Ipv4>) -> Vec<u8> {
    let mut pkt = vec![0u8; 240];
    pkt[0] = 1; // BOOTREQUEST
    pkt[1] = 1; // Ethernet
    pkt[2] = 6; // MAC length
    pkt[3] = 0;
    pkt[4..8].copy_from_slice(&xid.to_be_bytes());
    pkt[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // broadcast flag
    pkt[28..34].copy_from_slice(&mac);
    pkt[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
    // Options.
    let mut opts = Vec::new();
    opts.extend_from_slice(&[53, 1, msg_type.code()]);
    if let Some(ip) = req_ip {
        opts.extend_from_slice(&[50, 4]);
        opts.extend_from_slice(&ip);
    }
    if let Some(srv) = server_id {
        opts.extend_from_slice(&[54, 4]);
        opts.extend_from_slice(&srv);
    }
    // Parameter request list: subnet, router, DNS, lease time.
    opts.extend_from_slice(&[55, 4, 1, 3, 6, 51]);
    opts.push(255); // end
    pkt.extend_from_slice(&opts);
    pkt
}

/// Parse a DHCP message (fixed header + options).
pub fn parse_message(data: &[u8]) -> Result<DhcpMessage, &'static str> {
    if data.len() < 240 {
        return Err("packet too short for DHCP header");
    }
    if data[236..240] != DHCP_MAGIC_COOKIE {
        return Err("bad DHCP magic cookie");
    }
    let mut msg = DhcpMessage {
        xid: u32::from_be_bytes(data[4..8].try_into().unwrap()),
        your_ip: data[16..20].try_into().unwrap(),
        server_ip: data[20..24].try_into().unwrap(),
        ..Default::default()
    };
    parse_options(&data[240..], &mut msg)?;
    Ok(msg)
}

/// Parse the options area (TLV, 0 = pad, 255 = end).
pub fn parse_options(opts: &[u8], msg: &mut DhcpMessage) -> Result<(), &'static str> {
    let mut i = 0usize;
    while i < opts.len() {
        let code = opts[i];
        if code == 255 {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        if i + 1 >= opts.len() {
            return Err("truncated DHCP option");
        }
        let len = opts[i + 1] as usize;
        if i + 2 + len > opts.len() {
            return Err("DHCP option overruns packet");
        }
        let v = &opts[i + 2..i + 2 + len];
        match code {
            1 if len == 4 => msg.subnet_mask = Some(v.try_into().unwrap()),
            3 if len >= 4 => msg.router = Some(v[0..4].try_into().unwrap()),
            6 => {
                for chunk in v.chunks_exact(4) {
                    msg.dns_servers.push(chunk.try_into().unwrap());
                }
            }
            50 if len == 4 => msg.requested_ip = Some(v.try_into().unwrap()),
            51 if len == 4 => msg.lease_time_secs = Some(u32::from_be_bytes(v.try_into().unwrap())),
            53 if len == 1 => msg.msg_type = Some(DhcpMessageType::from_u8(v[0])),
            54 if len == 4 => msg.server_id = Some(v.try_into().unwrap()),
            _ => { /* unknown option: ignore */ }
        }
        i += 2 + len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::MockUdp;

    fn offer_packet(xid: u32) -> Vec<u8> {
        // Hand-built Offer: yiaddr 192.168.1.100, server 192.168.1.1.
        let mut pkt = vec![0u8; 240];
        pkt[0] = 2; // BOOTREPLY
        pkt[4..8].copy_from_slice(&xid.to_be_bytes());
        pkt[16..20].copy_from_slice(&[192, 168, 1, 100]);
        pkt[20..24].copy_from_slice(&[192, 168, 1, 1]);
        pkt[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        pkt.extend_from_slice(&[
            53, 1, 2, // Offer
            54, 4, 192, 168, 1, 1, // server id
            1, 4, 255, 255, 255, 0, // subnet
            3, 4, 192, 168, 1, 1, // router
            6, 8, 8, 8, 8, 8, 8, 8, 4, 4, // two DNS servers (8.8.8.8, 8.8.4.4)
            51, 4, 0, 0, 0x0e, 0x10, // lease 3600s
            255,
        ]);
        pkt
    }

    fn ack_packet(xid: u32) -> Vec<u8> {
        let mut pkt = offer_packet(xid);
        pkt[240 + 2] = 5; // option 53 value -> Ack (offset: 240 header + 53,1 then value)
        pkt
    }

    #[test]
    fn discover_packet_shape() {
        let pkt = build_discover(0x12345678, [0x02, 0, 0, 0, 0, 1]);
        assert_eq!(pkt[0], 1);
        assert_eq!(&pkt[4..8], &0x12345678u32.to_be_bytes());
        assert_eq!(&pkt[236..240], &DHCP_MAGIC_COOKIE);
        assert_eq!(&pkt[28..34], &[0x02, 0, 0, 0, 0, 1]);
        // option 53 = Discover, then end marker present
        assert!(pkt.windows(3).any(|w| w == [53, 1, 1]));
        assert_eq!(*pkt.last().unwrap(), 255);
    }

    #[test]
    fn request_packet_carries_requested_ip_and_server() {
        let pkt = build_request(7, [0; 6], [10, 0, 0, 5], [10, 0, 0, 1]);
        let msg = parse_message(&pkt).unwrap();
        assert_eq!(msg.msg_type, Some(DhcpMessageType::Request));
        assert_eq!(msg.requested_ip, Some([10, 0, 0, 5]));
        assert_eq!(msg.server_id, Some([10, 0, 0, 1]));
    }

    #[test]
    fn offer_options_parse() {
        let msg = parse_message(&offer_packet(42)).unwrap();
        assert_eq!(msg.xid, 42);
        assert_eq!(msg.msg_type, Some(DhcpMessageType::Offer));
        assert_eq!(msg.your_ip, [192, 168, 1, 100]);
        assert_eq!(msg.server_ip, [192, 168, 1, 1]);
        assert_eq!(msg.subnet_mask, Some([255, 255, 255, 0]));
        assert_eq!(msg.router, Some([192, 168, 1, 1]));
        assert_eq!(msg.dns_servers, vec![[8, 8, 8, 8], [8, 8, 4, 4]]);
        assert_eq!(msg.lease_time_secs, Some(3600));
        assert_eq!(msg.server_id, Some([192, 168, 1, 1]));
    }

    #[test]
    fn parse_rejects_short_and_bad_cookie() {
        assert!(parse_message(&[0u8; 10]).is_err());
        let mut pkt = offer_packet(1);
        pkt[236] = 0;
        assert!(parse_message(&pkt).is_err());
        // Unknown option + padding are skipped, not errors.
        let mut pkt = offer_packet(1);
        pkt.insert(240, 0); // pad at start of options
        assert!(parse_message(&pkt).is_ok());
    }

    #[test]
    fn full_exchange_discover_offer_request_ack() {
        let mut udp = MockUdp::new();
        let mut client = DhcpClient::new([0x02, 0, 0, 0, 0, 1], 0xabcd);
        client.discover(&mut udp).unwrap();
        assert_eq!(client.state, DhcpState::Discovering);
        assert_eq!(udp.sent.len(), 1);
        // Server replies with an Offer; poll() should send the Request.
        udp.queue_reply([192, 168, 1, 1], 67, offer_packet(0xabcd));
        assert!(client.poll(&mut udp, 0).unwrap().is_none());
        assert_eq!(client.state, DhcpState::Requesting);
        assert_eq!(udp.sent.len(), 2);
        // Server Acks; poll() returns the lease.
        udp.queue_reply([192, 168, 1, 1], 67, ack_packet(0xabcd));
        let lease = client.poll(&mut udp, 1000).unwrap().unwrap();
        assert_eq!(lease.ip, [192, 168, 1, 100]);
        assert_eq!(lease.subnet_mask, [255, 255, 255, 0]);
        assert_eq!(lease.router, [192, 168, 1, 1]);
        assert_eq!(lease.dns_server, [8, 8, 8, 8]);
        assert_eq!(lease.lease_time_secs, 3600);
        assert_eq!(lease.expires_at_ms, 1000 + 3600 * 1000);
        assert_eq!(client.state, DhcpState::Bound);
        assert!(!lease.is_expired(2000));
        assert!(lease.is_expired(1000 + 3600 * 1000));
    }

    #[test]
    fn wrong_xid_is_ignored_and_nak_fails() {
        let mut client = DhcpClient::new([0; 6], 99);
        client.state = DhcpState::Discovering;
        assert!(client.on_packet(&offer_packet(100), 0).unwrap().is_none());
        assert_eq!(client.state, DhcpState::Discovering);
        // Nak while requesting -> Failed.
        client.state = DhcpState::Requesting;
        let mut nak = offer_packet(99);
        nak[240 + 2] = 6; // Nak
        assert!(client.on_packet(&nak, 0).unwrap().is_none());
        assert_eq!(client.state, DhcpState::Failed);
    }
}
