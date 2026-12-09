//! Seat daemon (spec Part 2 Stage 2 + Part 3b): the seatd model.
//!
//! A small daemon that opens the privileged hardware nodes — the
//! GPU (`/dev/dri/card0`) and the input nodes (`/dev/input/event*`)
//! — and passes their file descriptors over a Unix socket
//! (SCM_RIGHTS) to whoever asks, so the compositor can run
//! unprivileged. The compositor asks for a device by name
//! (`gpu`, `input0`, `input1`, ...) and gets the live fd back.
//!
//! This module is the library half: the `rust-seat` binary is a
//! thin wrapper around [`SeatDaemon`], and [`request_gpu_fd`] /
//! [`request_device_fd`] are the client side (the spec's
//! `request_gpu_fd`, adapted — see the deviations below).
//!
//! Protocol (one request per connection, then close):
//!
//! ```text
//! client -> server:  "<name>\n"          (e.g. "gpu\n", max 64 bytes)
//! server -> client:  <kind-byte> + FD     (success; kind is 'D' or 'I')
//! server -> client:  "E" + <message>      (error; no fd)
//! ```
//!
//! The server degrades gracefully: a device node that cannot be
//! opened (missing hardware, wrong permissions, not a real device)
//! is logged and marked unavailable — the daemon still starts and
//! still serves the devices it does have. This VM has no GPU, so
//! the daemon must start, test, and pass its gate with stand-in
//! files (`/dev/null`, temp files) as its "devices".
//!
//! Deviations from the spec's §3b code, all deliberate:
//!
//! 1. **`UnixAddr` does not exist in rustix 0.38.** The spec's
//!    `UnixAddr::new(...)` is `SocketAddrUnix::new(...)` here, with
//!    `bind_unix` / `connect_unix` instead of `bind` / `connect`.
//! 2. **The client must name the device.** The spec's server only
//!    ever serves one device (the GPU), so it sends the fd
//!    unconditionally and its client just receives. This daemon
//!    serves the GPU plus N input nodes, so the request names one.
//!    `request_gpu_fd` is kept as the spec-shaped wrapper around
//!    the general `request_device_fd`.
//! 3. **Error replies carry a message.** The spec's reply is a
//!    single byte; an unknown device or a missing node would leave
//!    the client guessing. Here an error reply is `E` + a UTF-8
//!    message (no fd), and the client buffer is 256 bytes so the
//!    message survives.
//! 4. **The server is one-client-at-a-time, sequentially.** The
//!    spec's `serve_seat` is a blocking accept loop too; this keeps
//!    it, with a poll timeout on the listener so SIGTERM/SIGINT
//!    still shuts the daemon down promptly for a clean teardown
//!    (drop DRM master, revoke inputs, unlink the socket).

use polling::{Event, Events, Poller};
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::net::{
    bind_unix, connect_unix, listen, recvmsg, sendmsg, socket, AddressFamily, RecvAncillaryBuffer,
    RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
    SocketAddrUnix, SocketType,
};
use std::io::IoSlice;
use std::io::IoSliceMut;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Default seat socket path (spec §3b).
pub const DEFAULT_SEAT_SOCKET_PATH: &str = "/run/seat.sock";

/// Default GPU node (spec §3b).
pub const DEFAULT_GPU_PATH: &str = "/dev/dri/card0";

/// Longest request line the server accepts (device name + `\n`).
pub const MAX_REQUEST_BYTES: usize = 64;

/// Largest reply payload the client reads (1-byte kind + error
/// text). Success replies are 1 byte; error replies are `E` +
/// message.
const MAX_REPLY_BYTES: usize = 256;

/// Poll timeout in the daemon's accept loop: SIGTERM/SIGINT sets a
/// flag, and the loop notices it at most this long afterwards.
const ACCEPT_POLL_TIMEOUT: Duration = Duration::from_millis(100);

/// Poller key for the seat listener.
const SEAT_LISTENER_KEY: usize = 1;

/// What kind of device this is. The kind byte travels in the
/// success reply so the client can tell what it got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    /// A DRM/GPU node (`/dev/dri/card0`). Reply byte `D`.
    Gpu,
    /// An evdev input node (`/dev/input/event*`). Reply byte `I`.
    Input,
}

impl DeviceKind {
    /// The byte this kind travels as in a success reply.
    pub fn reply_byte(self) -> u8 {
        match self {
            DeviceKind::Gpu => b'D',
            DeviceKind::Input => b'I',
        }
    }

    /// Human-readable name.
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::Gpu => "gpu",
            DeviceKind::Input => "input",
        }
    }
}

/// One device the daemon serves: its name, kind, path, and the open
/// fd — or `None` when the node could not be opened (the device is
/// then unavailable, never fatal).
#[derive(Debug)]
pub struct SeatDevice {
    pub name: String,
    pub kind: DeviceKind,
    pub path: String,
    pub fd: Option<OwnedFd>,
}

impl SeatDevice {
    /// True when the node was opened and the fd can be handed out.
    pub fn available(&self) -> bool {
        self.fd.is_some()
    }
}

/// What the daemon serves: the socket path, the GPU node, and the
/// input nodes. Device paths are configurable by flag (and through
/// a manifest's `args`, which is how a supervised seat daemon gets
/// them); the defaults are the spec's paths.
#[derive(Clone, Debug)]
pub struct SeatConfig {
    pub socket_path: String,
    pub gpu_path: String,
    pub input_paths: Vec<String>,
}

impl Default for SeatConfig {
    fn default() -> Self {
        SeatConfig {
            socket_path: DEFAULT_SEAT_SOCKET_PATH.to_string(),
            gpu_path: DEFAULT_GPU_PATH.to_string(),
            input_paths: Vec::new(),
        }
    }
}

// -- Linux ioctls (spec §3b.2) ----------------------------------------

/// `DRM_IOCTL_SET_MASTER` — `_IO('d', 0x1e)`. Makes the fd's open
/// file description the DRM master (modesetting, flipping).
pub fn set_drm_master<Fd: AsFd>(fd: Fd) -> rustix::io::Result<()> {
    // SAFETY: `NoArg` carries no data; the opcode is the kernel's
    // documented DRM_IOCTL_SET_MASTER. The call can only fail with
    // an errno (not a DRM device, already mastered, ...), which the
    // caller handles.
    unsafe {
        rustix::ioctl::ioctl(
            fd,
            rustix::ioctl::NoArg::<rustix::ioctl::NoneOpcode<b'd', 0x1e, ()>>::new(),
        )
    }
}

/// `DRM_IOCTL_DROP_MASTER` — `_IO('d', 0x1f)`. Gives up DRM master
/// without closing the fd.
pub fn drop_drm_master<Fd: AsFd>(fd: Fd) -> rustix::io::Result<()> {
    // SAFETY: as `set_drm_master`.
    unsafe {
        rustix::ioctl::ioctl(
            fd,
            rustix::ioctl::NoArg::<rustix::ioctl::NoneOpcode<b'd', 0x1f, ()>>::new(),
        )
    }
}

/// `EVIOCREVOKE` — `_IOW('E', 0x91, int)`. Permanently severs the
/// compositor's access to this input fd (the kernel argument is
/// unused; 0 is passed).
pub fn revoke_input<Fd: AsFd>(fd: Fd) -> rustix::io::Result<()> {
    // SAFETY: `Setter` carries one `c_int`, which is what
    // EVIOCREVOKE expects; the value is ignored by the kernel.
    unsafe {
        rustix::ioctl::ioctl(
            fd,
            rustix::ioctl::Setter::<
                rustix::ioctl::WriteOpcode<b'E', 0x91, std::os::raw::c_int>,
                std::os::raw::c_int,
            >::new(0),
        )
    }
}

// -- Request parsing ----------------------------------------------------

/// Parse a request line (without its trailing `\n`) into a device
/// name. Empty, over-long, whitespace-containing, or non-UTF-8
/// requests are errors — the server answers `E`, it never guesses.
pub fn parse_request(bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("empty seat request".to_string());
    }
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(format!(
            "seat request is {} bytes, over the {MAX_REQUEST_BYTES}-byte limit",
            bytes.len()
        ));
    }
    let s =
        std::str::from_utf8(bytes).map_err(|_| "seat request is not valid UTF-8".to_string())?;
    let name = s.trim();
    if name.is_empty() {
        return Err("empty device name".to_string());
    }
    if name.chars().any(char::is_whitespace) {
        return Err(format!("device name {name:?} contains whitespace"));
    }
    Ok(name.to_string())
}

// -- Client side (spec §3b.3) -------------------------------------------

/// Ask the seat daemon for a device fd by name. Returns the live fd
/// on success; on failure the returned string is the daemon's error
/// message (unknown device, device unavailable, socket unreachable).
/// This is the spec's `request_gpu_fd`, generalised: the request
/// names the device because this daemon serves more than the GPU.
pub fn request_device_fd(socket_path: &str, name: &str) -> Result<OwnedFd, String> {
    let sock = socket(AddressFamily::UNIX, SocketType::SEQPACKET, None)
        .map_err(|e| format!("cannot create socket: {e}"))?;
    connect_unix(
        &sock,
        &SocketAddrUnix::new(socket_path).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("cannot connect to seat socket {socket_path}: {e}"))?;
    let request = format!("{name}\n");
    rustix::io::write(&sock, request.as_bytes())
        .map_err(|e| format!("cannot send seat request: {e}"))?;

    // One datagram back: 1-byte kind + SCM_RIGHTS fd on success,
    // `E` + message on error. The buffer is wide enough for the
    // error text (the spec's 1-byte client buffer would discard
    // it — deviation 3).
    let mut buf = [0u8; MAX_REPLY_BYTES];
    let mut iov = [IoSliceMut::new(&mut buf)];
    let mut space = [0u8; rustix::cmsg_space!(ScmRights(1))];
    let mut cmsg = RecvAncillaryBuffer::new(&mut space);
    let ret = recvmsg(&sock, &mut iov, &mut cmsg, RecvFlags::empty())
        .map_err(|e| format!("cannot read seat reply: {e}"))?;
    if ret.bytes == 0 {
        return Err("seat daemon closed the connection without a reply".to_string());
    }
    match buf[0] {
        b'E' => Err(String::from_utf8_lossy(&buf[1..ret.bytes]).into_owned()),
        b'D' | b'I' => {
            for msg in cmsg.drain() {
                if let RecvAncillaryMessage::ScmRights(mut fds) = msg {
                    if let Some(fd) = fds.next() {
                        return Ok(fd);
                    }
                }
            }
            Err("seat reply had no file descriptor attached".to_string())
        }
        other => Err(format!("seat daemon sent an unknown reply byte {other:#x}",)),
    }
}

/// Ask the seat daemon for the GPU fd. Thin wrapper around
/// [`request_device_fd`] with the name `"gpu"` — the spec's
/// `request_gpu_fd` shape.
pub fn request_gpu_fd(socket_path: &str) -> Result<OwnedFd, String> {
    request_device_fd(socket_path, "gpu")
}

// -- Server side (spec §3b.3) -------------------------------------------

/// The seat daemon: its devices plus the listening socket. Created
/// by [`SeatDaemon::new`], driven by [`SeatDaemon::run`], torn
/// down by [`SeatDaemon::teardown`].
pub struct SeatDaemon {
    devices: Vec<SeatDevice>,
    listener: OwnedFd,
    socket_path: String,
}

impl SeatDaemon {
    /// Bind the seat socket and open the configured devices. A
    /// socket bind failure is fatal (the daemon is useless without
    /// its socket — the supervisor restarts it per policy). A
    /// device that cannot be opened is a warning, never fatal: the
    /// device is marked unavailable and the daemon still serves the
    /// rest. The GPU node gets DRM master if the node supports it;
    /// a failure there is also a warning.
    pub fn new(config: SeatConfig) -> Result<Self, String> {
        if let Some(parent) = Path::new(&config.socket_path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
        }
        let _ = std::fs::remove_file(&config.socket_path);
        let listener = socket(AddressFamily::UNIX, SocketType::SEQPACKET, None)
            .map_err(|e| format!("cannot create seat socket: {e}"))?;
        let addr = SocketAddrUnix::new(config.socket_path.as_str())
            .map_err(|e| format!("bad seat socket path {}: {e}", config.socket_path))?;
        bind_unix(&listener, &addr)
            .map_err(|e| format!("cannot bind seat socket {}: {e}", config.socket_path))?;
        listen(&listener, 4)
            .map_err(|e| format!("cannot listen on seat socket {}: {e}", config.socket_path))?;
        rustix::fs::fcntl_setfl(&listener, OFlags::NONBLOCK)
            .map_err(|e| format!("cannot set seat socket non-blocking: {e}"))?;

        let mut devices = Vec::new();
        let gpu = open_device("gpu", DeviceKind::Gpu, &config.gpu_path);
        devices.push(gpu);
        for (i, path) in config.input_paths.iter().enumerate() {
            devices.push(open_device(&format!("input{i}"), DeviceKind::Input, path));
        }

        println!(
            "[seat] listening on {}, {} device(s) configured, {} available",
            config.socket_path,
            devices.len(),
            devices.iter().filter(|d| d.available()).count()
        );
        Ok(SeatDaemon {
            socket_path: config.socket_path.clone(),
            devices,
            listener,
        })
    }

    /// Socket path this daemon is listening on.
    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    /// Names of all configured devices, in order (`gpu`,
    /// `input0`, `input1`, ...).
    pub fn device_names(&self) -> Vec<String> {
        self.devices.iter().map(|d| d.name.clone()).collect()
    }

    /// True when the named device was opened and can be handed out.
    pub fn is_available(&self, name: &str) -> bool {
        self.devices
            .iter()
            .find(|d| d.name == name)
            .is_some_and(|d| d.available())
    }

    /// Serve clients until `shutdown` is set. One client at a time,
    /// sequentially (the spec's shape); the poll timeout means a
    /// SIGTERM/SIGINT flag is noticed within ~100 ms. Returns after
    /// a clean [`SeatDaemon::teardown`].
    pub fn run(&mut self, shutdown: &AtomicBool) {
        let poller = match Poller::new() {
            Ok(poller) => poller,
            Err(e) => {
                eprintln!("[seat] cannot create poller: {e}; exiting");
                return;
            }
        };
        if unsafe { poller.add(&self.listener, Event::readable(SEAT_LISTENER_KEY)) }.is_err() {
            eprintln!("[seat] cannot register listener with poller; exiting");
            return;
        }
        let mut events = Events::new();
        while !shutdown.load(Ordering::SeqCst) {
            events.clear();
            match poller.wait(&mut events, Some(ACCEPT_POLL_TIMEOUT)) {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("[seat] poll error: {e:?}");
                    continue;
                }
            }
            for ev in events.iter() {
                if ev.key == SEAT_LISTENER_KEY {
                    self.accept_all();
                }
            }
            // The poller is oneshot: re-arm the listener every
            // iteration, as the initctl server does.
            let _ = poller.modify(&self.listener, Event::readable(SEAT_LISTENER_KEY));
        }
        self.teardown();
    }

    /// Clean teardown: give up DRM master and revoke the input fds
    /// (both degrade to a warning on a node that does not support
    /// them), then unlink the socket file. The kernel releases the
    /// master anyway when the fd closes, so even a SIGKILL — which
    /// skips this path entirely — is safe.
    pub fn teardown(&mut self) {
        for device in &self.devices {
            if let Some(fd) = &device.fd {
                let result = match device.kind {
                    DeviceKind::Gpu => drop_drm_master(fd),
                    DeviceKind::Input => revoke_input(fd),
                };
                if let Err(e) = result {
                    eprintln!(
                        "[seat] warning: teardown ioctl on {} ({}) failed: {e}",
                        device.name, device.path
                    );
                }
            }
        }
        let _ = std::fs::remove_file(&self.socket_path);
        println!("[seat] shut down, socket removed");
    }

    /// Accept every pending client and serve each one, until the
    /// accept queue is drained (`WouldBlock` on the non-blocking
    /// listener).
    fn accept_all(&self) {
        loop {
            match rustix::net::accept(&self.listener) {
                Ok(client) => self.serve_client(&client),
                Err(e) if e == Errno::AGAIN => break,
                Err(e) if e == Errno::INTR => continue,
                Err(e) => {
                    eprintln!("[seat] accept error: {e}");
                    break;
                }
            }
        }
    }

    /// Serve one client: read one request line, look the device up,
    /// and send the reply (kind byte + fd, or `E` + message).
    /// A client that disconnects mid-request just ends the
    /// connection; a bad request gets an `E` reply, never a panic.
    fn serve_client(&self, client: &OwnedFd) {
        // One read, one packet: this socket is SOCK_SEQPACKET, so a
        // read returns a whole message and DISCARDS what does not
        // fit the buffer. Reading byte-by-byte would get the first
        // byte and throw the rest of the request away, then block
        // forever waiting for bytes the client already sent.
        let mut buf = [0u8; MAX_REQUEST_BYTES];
        let n = match rustix::io::read(client, &mut buf) {
            Ok(0) => return, // Client went away before a request.
            Ok(n) => n,
            Err(e) if e == Errno::INTR => return,
            Err(e) => {
                eprintln!("[seat] client read error: {e}");
                return;
            }
        };
        let name = match parse_request(&buf[..n]) {
            Ok(name) => name,
            Err(e) => {
                self.send_error(client, &e);
                return;
            }
        };
        match self.devices.iter().find(|d| d.name == name) {
            None => self.send_error(client, &format!("unknown device '{name}'")),
            Some(device) => match &device.fd {
                None => self.send_error(
                    client,
                    &format!(
                        "device '{name}' is unavailable ({} could not be opened)",
                        device.path
                    ),
                ),
                Some(fd) => {
                    let fds = [fd.as_fd()];
                    let mut space = [0u8; rustix::cmsg_space!(ScmRights(1))];
                    let mut cmsg = SendAncillaryBuffer::new(&mut space);
                    cmsg.push(SendAncillaryMessage::ScmRights(&fds));
                    let kind_byte = [device.kind.reply_byte()];
                    let payload = [IoSlice::new(&kind_byte)];
                    if let Err(e) = sendmsg(client, &payload, &mut cmsg, SendFlags::empty()) {
                        eprintln!("[seat] failed to send fd for '{name}': {e}");
                    }
                }
            },
        }
    }

    /// Send an `E` + message reply (no fd).
    fn send_error(&self, client: &OwnedFd, message: &str) {
        let mut reply = Vec::with_capacity(1 + message.len());
        reply.push(b'E');
        reply.extend_from_slice(message.as_bytes());
        if let Err(e) = rustix::io::write(client, &reply) {
            eprintln!("[seat] failed to send error reply: {e}");
        }
    }
}

impl Drop for SeatDaemon {
    fn drop(&mut self) {
        // Take the socket file with us so a stale file never blocks
        // the next bind (teardown already did the ioctls, if it ran).
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Open one device node for the registry. A failure is a warning
/// (logged) and the device is registered unavailable — the daemon
/// never dies over one missing node. The GPU node gets DRM master
/// when the node supports it; a failure there is a warning too.
fn open_device(name: &str, kind: DeviceKind, path: &str) -> SeatDevice {
    match rustix::fs::open(path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => {
            if kind == DeviceKind::Gpu {
                if let Err(e) = set_drm_master(&fd) {
                    eprintln!(
                        "[seat] warning: could not set DRM master on {path}: {e} (continuing without master)"
                    );
                }
            }
            println!("[seat] device {name} ({}) opened", kind.as_str());
            SeatDevice {
                name: name.to_string(),
                kind,
                path: path.to_string(),
                fd: Some(fd),
            }
        }
        Err(e) => {
            eprintln!(
                "[seat] warning: cannot open {path} for device {name}: {e} (device unavailable)"
            );
            SeatDevice {
                name: name.to_string(),
                kind,
                path: path.to_string(),
                fd: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_parsing_accepts_names() {
        assert_eq!(parse_request(b"gpu").unwrap(), "gpu");
        assert_eq!(parse_request(b"input0").unwrap(), "input0");
        assert_eq!(parse_request(b"  input1  ").unwrap(), "input1");
    }

    #[test]
    fn request_parsing_rejects_bad_input() {
        for bad in [&b""[..], &b"   "[..], &b"two words"[..], &[0xff, 0xfe]] {
            assert!(parse_request(bad).is_err(), "should reject {bad:?}");
        }
        let long = vec![b'x'; MAX_REQUEST_BYTES + 1];
        assert!(parse_request(&long).is_err());
    }

    #[test]
    fn ioctls_fail_gracefully_on_a_non_device() {
        // /dev/null is not a DRM node and not an evdev node: the
        // ioctls must fail with an errno (ENOTTY), never panic.
        // This is also the graceful-degradation path the daemon
        // takes on hardware that is not what it expected.
        let null = rustix::fs::open("/dev/null", OFlags::RDWR, Mode::empty()).unwrap();
        assert_eq!(set_drm_master(&null).unwrap_err(), Errno::NOTTY);
        assert_eq!(drop_drm_master(&null).unwrap_err(), Errno::NOTTY);
        assert_eq!(revoke_input(&null).unwrap_err(), Errno::NOTTY);
    }

    #[test]
    fn device_kind_bytes_are_spec_shaped() {
        assert_eq!(DeviceKind::Gpu.reply_byte(), b'D');
        assert_eq!(DeviceKind::Input.reply_byte(), b'I');
    }
}
