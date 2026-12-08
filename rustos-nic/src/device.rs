//! The `NetworkDevice` trait: what the network stack (`rustos-net`)
//! consumes, no matter which NIC is underneath.
//!
//! A real driver (e1000, virtio-net) implements this trait by talking
//! to its descriptor rings; tests use `MockNic`, which loopbacks
//! frames in memory.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt;

/// An Ethernet MAC address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    /// `52:54:00:12:34:56` — the format QEMU / `ip link` show.
    pub fn format(&self, out: &mut [u8]) -> usize {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut n = 0;
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 && n < out.len() {
                out[n] = b':';
                n += 1;
            }
            if n + 2 <= out.len() {
                out[n] = HEX[(b >> 4) as usize];
                out[n + 1] = HEX[(b & 0xF) as usize];
                n += 2;
            }
        }
        n
    }

    pub fn to_string_lossy(&self) -> alloc::string::String {
        let mut buf = [0u8; 17];
        let n = self.format(&mut buf);
        alloc::string::String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    /// True for the all-zero address (no MAC assigned yet).
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 6]
    }
    /// True for a multicast address (least-significant bit of the
    /// first octet set).
    pub fn is_multicast(&self) -> bool {
        self.0[0] & 1 != 0
    }
    /// True for the broadcast address ff:ff:ff:ff:ff:ff.
    pub fn is_broadcast(&self) -> bool {
        self.0 == [0xFF; 6]
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_string_lossy())
    }
}

/// Errors a NIC operation can return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    /// The link is down.
    LinkDown,
    /// The frame is empty or larger than the MTU / `MAX_FRAME_LEN`.
    BadFrame(usize),
    /// The transmit ring is full.
    TxRingFull,
    /// No frame is waiting to be received.
    NoFrame,
    /// The supplied receive buffer is too small for the frame.
    BufferTooSmall(usize),
    /// The device is not initialised.
    NotInitialised,
    /// A hardware error (descriptor error bits, etc.).
    Hardware(u32),
}

/// The interface every NIC driver presents to the network stack.
pub trait NetworkDevice {
    /// The device's MAC address.
    fn mac_address(&self) -> MacAddress;
    /// True when the physical link is up.
    fn link_up(&self) -> bool;
    /// Maximum frame size (MTU + Ethernet header + CRC), typically 1518.
    fn mtu(&self) -> usize;
    /// Queue one Ethernet frame for transmission. Returns the number
    /// of bytes queued.
    fn send_frame(&mut self, frame: &[u8]) -> Result<usize, NetError>;
    /// Receive one frame, if one is waiting. `Ok(None)` means no
    /// frame yet (not an error). Returns the frame length.
    fn recv_frame(&mut self, buf: &mut [u8]) -> Result<Option<usize>, NetError>;
}

/// An in-memory NIC for host tests (and for the network stack's
/// tests): `send_frame` enqueues a frame, `recv_frame` dequeues one
/// — a loopback. The link is up by default.
pub struct MockNic {
    mac: MacAddress,
    mtu: usize,
    link: bool,
    queue: VecDeque<Vec<u8>>,
    sent: u64,
    received: u64,
    dropped: u64,
}

impl MockNic {
    pub fn new(mac: MacAddress) -> Self {
        Self { mac, mtu: 1518, link: true, queue: VecDeque::new(), sent: 0, received: 0, dropped: 0 }
    }
    pub fn set_link(&mut self, up: bool) {
        self.link = up;
    }
    pub fn set_mtu(&mut self, mtu: usize) {
        self.mtu = mtu;
    }
    /// Frames waiting to be received.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }
    pub fn sent_count(&self) -> u64 {
        self.sent
    }
    pub fn received_count(&self) -> u64 {
        self.received
    }
    pub fn dropped_count(&self) -> u64 {
        self.dropped
    }
    /// Inject a frame as if the wire delivered it.
    pub fn inject(&mut self, frame: &[u8]) {
        if frame.len() <= self.mtu {
            self.queue.push_back(frame.to_vec());
        } else {
            self.dropped += 1;
        }
    }
}

impl NetworkDevice for MockNic {
    fn mac_address(&self) -> MacAddress {
        self.mac
    }
    fn link_up(&self) -> bool {
        self.link
    }
    fn mtu(&self) -> usize {
        self.mtu
    }
    fn send_frame(&mut self, frame: &[u8]) -> Result<usize, NetError> {
        if !self.link {
            return Err(NetError::LinkDown);
        }
        if frame.is_empty() || frame.len() > self.mtu {
            return Err(NetError::BadFrame(frame.len()));
        }
        self.queue.push_back(frame.to_vec());
        self.sent += 1;
        Ok(frame.len())
    }
    fn recv_frame(&mut self, buf: &mut [u8]) -> Result<Option<usize>, NetError> {
        let Some(frame) = self.queue.pop_front() else { return Ok(None) };
        if buf.len() < frame.len() {
            self.dropped += 1;
            return Err(NetError::BufferTooSmall(frame.len()));
        }
        buf[..frame.len()].copy_from_slice(&frame);
        self.received += 1;
        Ok(Some(frame.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac() -> MacAddress {
        MacAddress([0x52, 0x54, 0x00, 0x12, 0x34, 0x56])
    }

    #[test]
    fn mac_formatting() {
        assert_eq!(mac().to_string_lossy(), "52:54:00:12:34:56");
        assert_eq!(MacAddress([0xFF; 6]).to_string_lossy(), "ff:ff:ff:ff:ff:ff");
        assert!(MacAddress::default().is_zero());
        assert!(MacAddress([0xFF; 6]).is_broadcast());
        assert!(MacAddress([0x01, 0, 0, 0, 0, 0]).is_multicast());
        assert!(!mac().is_multicast());
    }

    #[test]
    fn mock_nic_loopback_round_trip() {
        let mut nic = MockNic::new(mac());
        assert!(nic.link_up());
        assert_eq!(nic.mac_address(), mac());
        let frame = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0x08, 0x00];
        assert_eq!(nic.send_frame(&frame).unwrap(), frame.len());
        assert_eq!(nic.queued(), 1);
        let mut buf = [0u8; 1518];
        assert_eq!(nic.recv_frame(&mut buf).unwrap(), Some(frame.len()));
        assert_eq!(&buf[..frame.len()], &frame);
        assert_eq!(nic.sent_count(), 1);
        assert_eq!(nic.received_count(), 1);
        // Queue is empty now.
        assert_eq!(nic.recv_frame(&mut buf).unwrap(), None);
    }

    #[test]
    fn mock_nic_rejects_bad_frames_and_link_down() {
        let mut nic = MockNic::new(mac());
        assert_eq!(nic.send_frame(&[]), Err(NetError::BadFrame(0)));
        assert_eq!(nic.send_frame(&[0u8; 2000]), Err(NetError::BadFrame(2000)));
        nic.set_link(false);
        assert_eq!(nic.send_frame(&[1, 2, 3]), Err(NetError::LinkDown));
        assert!(!nic.link_up());
    }

    #[test]
    fn mock_nic_recv_buffer_too_small() {
        let mut nic = MockNic::new(mac());
        nic.inject(&[1, 2, 3, 4, 5, 6]);
        let mut small = [0u8; 4];
        assert_eq!(nic.recv_frame(&mut small), Err(NetError::BufferTooSmall(6)));
        assert_eq!(nic.dropped_count(), 1);
    }

    #[test]
    fn mock_nic_inject_drops_oversize() {
        let mut nic = MockNic::new(mac());
        nic.inject(&[0u8; 2000]);
        assert_eq!(nic.queued(), 0);
        assert_eq!(nic.dropped_count(), 1);
    }
}
