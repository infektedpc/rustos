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
//!
//! client -> server:  "switch <name>\n" | "create <name>\n"
//!                    | "end <name>\n" | "session\n" | "sessions\n"
//! server -> client:  "O" + <message>      (success; no fd)
//! server -> client:  "E" + <message>      (error; no fd)
//! ```
//!
//! Sessions: the daemon tracks named sessions (`seat0` is the
//! default, active at startup). One session is active at a time;
//! it holds DRM master and the live input fds. `switch <name>`
//! deactivates the current session — DRM master is dropped and
//! every input node is revoked (EVIOCREVOKE) and re-opened, so no
//! fd from the old session stays live — then activates the new
//! one (DRM master set). `end <name>` ends a session, falling
//! back to `seat0` when the active session ends. Device requests
//! (`gpu`, `input0`, ...) are granted to the active session and
//! recorded against it.
//!
//! VT detection: on a real console the daemon also watches
//! `/dev/tty0` (VT_GETSTATE, polled) and maps a VT switch to the
//! session named `tty<N>` — VT 2 activates session `tty2` when
//! it exists. Detection only: the daemon never moves the kernel
//! VT itself (no VT_ACTIVATE). With no console the monitor is
//! unavailable and the socket commands are the only switch path.
//!
//! The server degrades gracefully: a device node that cannot be
//! opened (missing hardware, wrong permissions, not a real device)
//! is logged and marked unavailable — the daemon still starts and
//! still serves the devices it does have. This VM has no GPU, so
//! the daemon must start, test, and pass its gate with stand-in
//! files (`/dev/null`, temp files) as its "devices". The same
//! applies to the switch ioctls: on a stand-in the DRM/EVIOC
//! calls fail with ENOTTY, the switch still completes, and the
//! event log records the outcome as degraded instead of crashing
//! or wedging the daemon.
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
//! 5. **Session commands extend the protocol.** The spec's
//!    protocol has only device requests; `switch` / `create` /
//!    `end` / `session` / `sessions` are this crate's addition,
//!    answered with an `O` + message reply (no fd). Old clients
//!    that only ever send device names are unaffected.
//! 6. **VT detection is poll-based VT_GETSTATE, not the
//!    VT_PROCESS acquire/release handshake.** The daemon notices
//!    a switch someone else made (e.g. `chvt`, Ctrl+Alt+Fx) and
//!    moves the seat session to match; it does not register for
//!    release/acquire signals and never blocks a console switch.
//!    The handshake is a later piece if the daemon ever needs to
//!    *drive* VT switches instead of following them.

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

/// Name of the session the daemon starts with. It always exists
/// and is active at startup; it cannot be ended (see
/// [`SeatDaemon::end_session`]).
pub const DEFAULT_SESSION_NAME: &str = "seat0";

/// Default console for VT detection (`/dev/tty0`). Overridable
/// with `--console`; `--no-vt` disables VT detection entirely.
pub const DEFAULT_CONSOLE_PATH: &str = "/dev/tty0";

/// How many accept-loop iterations pass between VT polls (the
/// loop polls every ~100 ms, so this is roughly one VT check per
/// 500 ms — an ioctl per check is cheap, but there is no reason
/// to do it ten times a second).
const VT_POLL_EVERY: u64 = 5;

/// Longest session-event log kept on the daemon (oldest entries
/// drop off; the log exists so tests — and a future status
/// command — can prove what a switch did).
const MAX_EVENT_LOG: usize = 128;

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
/// then unavailable, never fatal). `generation` counts opens: 1 on
/// the first open, +1 on every re-open after a session switch
/// revokes the node — so a switch that hands out a fresh fd is
/// observable without real hardware.
#[derive(Debug)]
pub struct SeatDevice {
    pub name: String,
    pub kind: DeviceKind,
    pub path: String,
    pub fd: Option<OwnedFd>,
    pub generation: u64,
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
/// them); the defaults are the spec's paths. `console_path` is the
/// VT console to watch (`Some("/dev/tty0")` by default); `None`
/// disables VT detection entirely.
#[derive(Clone, Debug)]
pub struct SeatConfig {
    pub socket_path: String,
    pub gpu_path: String,
    pub input_paths: Vec<String>,
    pub console_path: Option<String>,
}

impl Default for SeatConfig {
    fn default() -> Self {
        SeatConfig {
            socket_path: DEFAULT_SEAT_SOCKET_PATH.to_string(),
            gpu_path: DEFAULT_GPU_PATH.to_string(),
            input_paths: Vec::new(),
            console_path: Some(DEFAULT_CONSOLE_PATH.to_string()),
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

// -- Virtual terminals (VT detection) ----------------------------------

/// `struct vt_stat` from `<linux/vt.h>`: the active VT number, the
/// signal the console is waiting on, and a bitmask of which VTs
/// are in use. Only `v_active` is read here.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct VtStat {
    v_active: u16,
    v_signal: u16,
    v_state: u16,
}

/// `VT_GETSTATE` — `_IOR('V', 0x02, struct vt_stat)`. Returns the
/// number of the currently active virtual terminal. Read-only and
/// safe: it changes nothing, which is why the daemon polls it
/// instead of running the VT_PROCESS acquire/release handshake
/// (see the module deviations).
pub fn vt_getstate<Fd: AsFd>(fd: Fd) -> rustix::io::Result<u16> {
    // SAFETY: `Getter` carries the kernel's struct vt_stat layout
    // (three u16s, 6 bytes); the call can only fail with an errno.
    unsafe {
        let stat = rustix::ioctl::ioctl(
            fd,
            rustix::ioctl::Getter::<rustix::ioctl::ReadOpcode<b'V', 0x02, VtStat>, VtStat>::new(),
        )?;
        Ok(stat.v_active)
    }
}

/// The session name a VT number maps to: VT 2 is session `tty2`.
/// Sessions named this way are the ones a real console switch
/// lands on; any other name is socket-only.
pub fn session_name_for_vt(vt: u16) -> String {
    format!("tty{vt}")
}

/// Poll-based VT monitor: opens the console once and re-reads
/// VT_GETSTATE on a schedule. It never drives a switch — it only
/// notices one (someone else, e.g. `chvt` or Ctrl+Alt+Fx, moved
/// the console) so the daemon can move the seat session to match.
/// With no console the monitor is unavailable and `poll` always
/// returns `None`; the daemon then works purely on socket
/// commands. An ioctl failure (not a real VT) also disables the
/// monitor, after one warning line.
pub struct VtMonitor {
    console: Option<OwnedFd>,
    console_path: String,
    last_active: Option<u16>,
    error_logged: bool,
    /// Test-only injected VT number, consumed by the next `poll`.
    #[cfg(test)]
    fake_next: Option<u16>,
}

impl VtMonitor {
    /// Open the console. A failure is not fatal — the monitor is
    /// simply unavailable, and the caller logs it once.
    pub fn new(console_path: &str) -> Self {
        match rustix::fs::open(
            console_path,
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                println!("[seat] VT console {console_path} opened; watching for VT switches");
                VtMonitor {
                    console: Some(fd),
                    console_path: console_path.to_string(),
                    last_active: None,
                    error_logged: false,
                    #[cfg(test)]
                    fake_next: None,
                }
            }
            Err(e) => {
                eprintln!(
                    "[seat] no VT console at {console_path}: {e} \
                     (VT detection disabled; switch sessions with the socket command)"
                );
                VtMonitor {
                    console: None,
                    console_path: console_path.to_string(),
                    last_active: None,
                    error_logged: false,
                    #[cfg(test)]
                    fake_next: None,
                }
            }
        }
    }

    /// True when the console opened and VT_GETSTATE has not failed
    /// on it yet.
    pub fn available(&self) -> bool {
        self.console.is_some()
    }

    /// Read the active VT number now (an error when there is no
    /// console, or the node is not a VT).
    pub fn active_vt(&self) -> rustix::io::Result<u16> {
        match &self.console {
            Some(fd) => vt_getstate(fd),
            None => Err(Errno::NODEV),
        }
    }

    /// Re-read the active VT. Returns `Some(vt)` when it changed
    /// since the last successful read; the first successful read
    /// is the baseline, not a switch. Returns `None` when nothing
    /// changed, when there is no console, or after an ioctl
    /// failure (which disables the monitor).
    pub fn poll(&mut self) -> Option<u16> {
        #[cfg(test)]
        if let Some(vt) = self.fake_next.take() {
            let changed = self.last_active != Some(vt);
            self.last_active = Some(vt);
            return if changed { Some(vt) } else { None };
        }
        let fd = self.console.as_ref()?;
        match vt_getstate(fd) {
            Ok(vt) => {
                if self.last_active.is_none() {
                    self.last_active = Some(vt);
                    None
                } else if self.last_active == Some(vt) {
                    None
                } else {
                    self.last_active = Some(vt);
                    Some(vt)
                }
            }
            Err(e) => {
                if !self.error_logged {
                    eprintln!(
                        "[seat] warning: VT_GETSTATE on {} failed: {e} (VT detection disabled)",
                        self.console_path
                    );
                    self.error_logged = true;
                }
                self.console = None;
                None
            }
        }
    }

    /// Test-only: a monitor with a fake baseline VT and no
    /// console, so `poll` can be driven with [`VtMonitor::inject`].
    #[cfg(test)]
    pub fn fake(initial: u16) -> Self {
        VtMonitor {
            console: None,
            console_path: String::new(),
            last_active: Some(initial),
            error_logged: false,
            fake_next: None,
        }
    }

    /// Test-only: make the next `poll` observe this VT number.
    #[cfg(test)]
    pub fn inject(&mut self, vt: u16) {
        self.fake_next = Some(vt);
    }
}

// -- Sessions -----------------------------------------------------------

/// One seat session: its name and the grants it currently holds.
/// A grant is dead the moment its session is deactivated — the
/// revoke on switch-away covers every input node, so the lists
/// here are accounting (what a status command would show), not
/// the mechanism that keeps a stale fd from working.
#[derive(Clone, Debug)]
pub struct SeatSession {
    pub name: String,
    pub gpu_granted: bool,
    pub inputs_granted: Vec<String>,
}

/// A step the daemon took, recorded in the event log (see
/// [`SeatDaemon::events`]). The `ok` fields are the ioctl
/// outcome: `false` is the degraded path (a stand-in device that
/// is not a real DRM/evdev node), never a crash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    SessionCreated { name: String },
    SessionActivated { name: String },
    SessionDeactivated { name: String },
    SessionEnded { name: String },
    MasterSet { session: String, ok: bool },
    MasterDropped { session: String, ok: bool },
    InputRevoked { device: String, ok: bool },
    InputReopened { device: String, generation: u64 },
    InputReopenFailed { device: String },
    VtSwitchObserved { vt: u16 },
}

/// A parsed seat request: either a device request or a session
/// command. The command words (`switch`, `create`, `end`,
/// `session`, `sessions`) are reserved — a device can never be
/// named one of them, because devices are named `gpu` /
/// `input<N>` by the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeatCommand {
    Device(String),
    Create(String),
    Switch(String),
    End(String),
    Active,
    List,
}

/// Session names are short, whitespace-free identifiers
/// (`seat0`, `tty1`, `compositor`). The 32-character cap keeps a
/// `switch` line inside the 64-byte request limit.
pub fn valid_session_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("session name is empty".to_string());
    }
    if name.len() > 32 {
        return Err(format!("session name {name:?} is over 32 characters"));
    }
    if name.chars().any(char::is_whitespace) {
        return Err(format!("session name {name:?} contains whitespace"));
    }
    Ok(())
}

/// Parse one request line into a [`SeatCommand`]. The line is the
/// raw packet bytes (trailing `\n` included); device names go
/// through the same validation as before.
pub fn parse_seat_command(line: &[u8]) -> Result<SeatCommand, String> {
    if line.is_empty() {
        return Err("empty seat request".to_string());
    }
    if line.len() > MAX_REQUEST_BYTES {
        return Err(format!(
            "seat request is {} bytes, over the {MAX_REQUEST_BYTES}-byte limit",
            line.len()
        ));
    }
    let text =
        std::str::from_utf8(line).map_err(|_| "seat request is not valid UTF-8".to_string())?;
    let mut words = text.split_whitespace();
    let first = words
        .next()
        .ok_or_else(|| "empty seat request".to_string())?;
    let rest = |words: &mut std::str::SplitWhitespace<'_>| -> Result<String, String> {
        let name = words
            .next()
            .ok_or_else(|| format!("{first} needs a session name"))?;
        if words.next().is_some() {
            return Err(format!("{first} takes exactly one session name"));
        }
        valid_session_name(name)?;
        Ok(name.to_string())
    };
    match first {
        "switch" => Ok(SeatCommand::Switch(rest(&mut words)?)),
        "create" => Ok(SeatCommand::Create(rest(&mut words)?)),
        "end" => Ok(SeatCommand::End(rest(&mut words)?)),
        "session" => {
            if words.next().is_some() {
                return Err("session takes no argument".to_string());
            }
            Ok(SeatCommand::Active)
        }
        "sessions" => {
            if words.next().is_some() {
                return Err("sessions takes no argument".to_string());
            }
            Ok(SeatCommand::List)
        }
        _ => Ok(SeatCommand::Device(parse_request(text.trim().as_bytes())?)),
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

/// One reply from the seat daemon: the kind byte, the text
/// payload, and an fd when one was attached (`D`/`I` replies).
pub struct SeatReply {
    pub kind: u8,
    pub text: Vec<u8>,
    pub fd: Option<OwnedFd>,
}

/// Send one request line and read one reply datagram back. An `E`
/// reply is an error carrying the daemon's message; any other kind
/// is returned for the caller to interpret. This is the shared
/// half of `request_device_fd` and `seat_command`.
fn exchange(socket_path: &str, request: &str) -> Result<SeatReply, String> {
    let sock = socket(AddressFamily::UNIX, SocketType::SEQPACKET, None)
        .map_err(|e| format!("cannot create socket: {e}"))?;
    connect_unix(
        &sock,
        &SocketAddrUnix::new(socket_path).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("cannot connect to seat socket {socket_path}: {e}"))?;
    rustix::io::write(&sock, request.as_bytes())
        .map_err(|e| format!("cannot send seat request: {e}"))?;

    // One datagram back: 1-byte kind + SCM_RIGHTS fd on a device
    // success, `O` + message on a command success, `E` + message
    // on error. The buffer is wide enough for the error text (the
    // spec's 1-byte client buffer would discard it — deviation 3).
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
        kind => {
            let mut fd = None;
            for msg in cmsg.drain() {
                if let RecvAncillaryMessage::ScmRights(mut fds) = msg {
                    if let Some(f) = fds.next() {
                        fd = Some(f);
                    }
                }
            }
            Ok(SeatReply {
                kind,
                text: buf[1..ret.bytes].to_vec(),
                fd,
            })
        }
    }
}

/// Ask the seat daemon for a device fd by name. Returns the live fd
/// on success; on failure the returned string is the daemon's error
/// message (unknown device, device unavailable, socket unreachable).
/// This is the spec's `request_gpu_fd`, generalised: the request
/// names the device because this daemon serves more than the GPU.
pub fn request_device_fd(socket_path: &str, name: &str) -> Result<OwnedFd, String> {
    let reply = exchange(socket_path, &format!("{name}\n"))?;
    match reply.kind {
        b'D' | b'I' => reply
            .fd
            .ok_or_else(|| "seat reply had no file descriptor attached".to_string()),
        other => Err(format!("seat daemon sent an unknown reply byte {other:#x}")),
    }
}

/// Ask the seat daemon for the GPU fd. Thin wrapper around
/// [`request_device_fd`] with the name `"gpu"` — the spec's
/// `request_gpu_fd` shape.
pub fn request_gpu_fd(socket_path: &str) -> Result<OwnedFd, String> {
    request_device_fd(socket_path, "gpu")
}

/// Send a session command (`switch <name>`, `create <name>`,
/// `end <name>`, `session`, `sessions`) and return the daemon's
/// `O` reply text, or the daemon's error message on failure.
pub fn seat_command(socket_path: &str, command: &str) -> Result<String, String> {
    let reply = exchange(socket_path, &format!("{command}\n"))?;
    match reply.kind {
        b'O' => Ok(String::from_utf8_lossy(&reply.text).into_owned()),
        other => Err(format!("seat daemon sent an unknown reply byte {other:#x}")),
    }
}

// -- Server side (spec §3b.3) -------------------------------------------

/// The seat daemon: its devices plus the listening socket, the
/// sessions it tracks, and the event log that records what every
/// switch did. Created by [`SeatDaemon::new`], driven by
/// [`SeatDaemon::run`], torn down by [`SeatDaemon::teardown`].
pub struct SeatDaemon {
    devices: Vec<SeatDevice>,
    listener: OwnedFd,
    socket_path: String,
    sessions: Vec<SeatSession>,
    active_session: String,
    event_log: Vec<SessionEvent>,
    vt: Option<VtMonitor>,
}

impl SeatDaemon {
    /// Bind the seat socket and open the configured devices. A
    /// socket bind failure is fatal (the daemon is useless without
    /// its socket — the supervisor restarts it per policy). A
    /// device that cannot be opened is a warning, never fatal: the
    /// device is marked unavailable and the daemon still serves the
    /// rest. The default session (`seat0`) starts active and is
    /// made DRM master here — activation, not the device open, is
    /// what sets master now, so the event log records it like
    /// every later switch. The VT monitor is built from the
    /// config; with no console it is simply unavailable.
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
        let mut daemon = SeatDaemon {
            socket_path: config.socket_path.clone(),
            devices,
            listener,
            sessions: vec![SeatSession {
                name: DEFAULT_SESSION_NAME.to_string(),
                gpu_granted: false,
                inputs_granted: Vec::new(),
            }],
            active_session: DEFAULT_SESSION_NAME.to_string(),
            event_log: Vec::new(),
            vt: config.console_path.as_deref().map(VtMonitor::new),
        };
        daemon.record(SessionEvent::SessionCreated {
            name: DEFAULT_SESSION_NAME.to_string(),
        });
        daemon.record(SessionEvent::SessionActivated {
            name: DEFAULT_SESSION_NAME.to_string(),
        });
        daemon.set_master(DEFAULT_SESSION_NAME);
        if let Some(vt) = &daemon.vt {
            if let Ok(active) = vt.active_vt() {
                println!("[seat] VT console active VT is {active}");
            }
        }
        Ok(daemon)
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

    /// How many times the named device has been opened (1 on the
    /// first open, +1 on every re-open after a switch revoked it).
    pub fn device_generation(&self, name: &str) -> Option<u64> {
        self.devices
            .iter()
            .find(|d| d.name == name)
            .map(|d| d.generation)
    }

    /// The active session's name.
    pub fn active_session(&self) -> &str {
        &self.active_session
    }

    /// Names of all sessions, in creation order.
    pub fn session_names(&self) -> Vec<String> {
        self.sessions.iter().map(|s| s.name.clone()).collect()
    }

    /// One session's grant record, or `None` when it does not exist.
    pub fn session(&self, name: &str) -> Option<&SeatSession> {
        self.sessions.iter().find(|s| s.name == name)
    }

    /// The event log: every switch step the daemon took, oldest
    /// first (capped at [`MAX_EVENT_LOG`] entries).
    pub fn events(&self) -> &[SessionEvent] {
        &self.event_log
    }

    /// True when VT detection is running (a console opened and
    /// VT_GETSTATE has not failed on it).
    pub fn vt_available(&self) -> bool {
        self.vt.as_ref().is_some_and(|vt| vt.available())
    }

    /// Record one event, dropping the oldest when the log is full.
    fn record(&mut self, event: SessionEvent) {
        self.event_log.push(event);
        if self.event_log.len() > MAX_EVENT_LOG {
            self.event_log.remove(0);
        }
    }

    /// Index of the GPU device, if one is configured.
    fn gpu_index(&self) -> Option<usize> {
        self.devices.iter().position(|d| d.kind == DeviceKind::Gpu)
    }

    /// Set DRM master for the session becoming active. Records
    /// the outcome (ok or degraded) in the event log; a failure
    /// is a warning, never fatal.
    fn set_master(&mut self, session: &str) {
        let Some(i) = self.gpu_index() else {
            return;
        };
        if self.devices[i].fd.is_none() {
            return;
        }
        let path = self.devices[i].path.clone();
        let result = set_drm_master(self.devices[i].fd.as_ref().unwrap());
        match result {
            Ok(()) => self.record(SessionEvent::MasterSet {
                session: session.to_string(),
                ok: true,
            }),
            Err(e) => {
                eprintln!(
                    "[seat] warning: could not set DRM master on {path}: {e} (continuing without master)"
                );
                self.record(SessionEvent::MasterSet {
                    session: session.to_string(),
                    ok: false,
                });
            }
        }
    }

    /// Drop DRM master for the session going inactive. Records
    /// the outcome; a failure is a warning, never fatal.
    fn drop_master(&mut self, session: &str) {
        let Some(i) = self.gpu_index() else {
            return;
        };
        if self.devices[i].fd.is_none() {
            return;
        }
        let path = self.devices[i].path.clone();
        let result = drop_drm_master(self.devices[i].fd.as_ref().unwrap());
        match result {
            Ok(()) => self.record(SessionEvent::MasterDropped {
                session: session.to_string(),
                ok: true,
            }),
            Err(e) => {
                eprintln!("[seat] warning: could not drop DRM master on {path}: {e}");
                self.record(SessionEvent::MasterDropped {
                    session: session.to_string(),
                    ok: false,
                });
            }
        }
    }

    /// Revoke every input node the daemon holds and re-open it, so
    /// no session keeps a live fd from an earlier activation.
    /// EVIOCREVOKE kills the open file description the daemon's fd
    /// (and every SCM_RIGHTS copy of it) refers to, so the re-open
    /// is not optional — it is what makes the next activation
    /// servable. Each step records its outcome; a failure is a
    /// warning, never fatal.
    fn revoke_and_reopen_inputs(&mut self) {
        for i in 0..self.devices.len() {
            if self.devices[i].kind != DeviceKind::Input {
                continue;
            }
            if self.devices[i].fd.is_none() {
                continue;
            }
            let name = self.devices[i].name.clone();
            let path = self.devices[i].path.clone();
            let result = revoke_input(self.devices[i].fd.as_ref().unwrap());
            match result {
                Ok(()) => self.record(SessionEvent::InputRevoked {
                    device: name.clone(),
                    ok: true,
                }),
                Err(e) => {
                    eprintln!(
                        "[seat] warning: EVIOCREVOKE on {path} failed: {e} (fd may still be live)"
                    );
                    self.record(SessionEvent::InputRevoked {
                        device: name.clone(),
                        ok: false,
                    });
                }
            }
            // The old description is revoked (or the ioctl failed
            // and the fd is suspect either way): drop it and open
            // fresh.
            self.devices[i].fd = None;
            match rustix::fs::open(&path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
                Ok(fd) => {
                    self.devices[i].fd = Some(fd);
                    self.devices[i].generation += 1;
                    let generation = self.devices[i].generation;
                    self.record(SessionEvent::InputReopened {
                        device: name,
                        generation,
                    });
                }
                Err(e) => {
                    eprintln!(
                        "[seat] warning: could not re-open input {path}: {e} \
                         (device unavailable until the daemon restarts)"
                    );
                    self.record(SessionEvent::InputReopenFailed { device: name });
                }
            }
        }
    }

    /// Deactivate the active session: drop DRM master, revoke and
    /// re-open every input node, and clear the session's grants
    /// (they are dead now — the fds they named were revoked). The
    /// session itself survives, inactive, and can be switched
    /// back to.
    fn deactivate_active(&mut self) {
        let outgoing = self.active_session.clone();
        self.drop_master(&outgoing);
        self.revoke_and_reopen_inputs();
        if let Some(session) = self.sessions.iter_mut().find(|s| s.name == outgoing) {
            session.gpu_granted = false;
            session.inputs_granted.clear();
        }
        self.record(SessionEvent::SessionDeactivated { name: outgoing });
    }

    /// Activate a session (it must already exist): set DRM master
    /// and mark it active. The inputs it is served afterwards are
    /// fresh — `deactivate_active` re-opened them.
    fn activate(&mut self, name: &str) {
        self.set_master(name);
        self.active_session = name.to_string();
        self.record(SessionEvent::SessionActivated {
            name: name.to_string(),
        });
    }

    /// Create a new inactive session. A duplicate name or an
    /// invalid name is an error; the daemon is unchanged.
    pub fn create_session(&mut self, name: &str) -> Result<(), String> {
        valid_session_name(name)?;
        if self.sessions.iter().any(|s| s.name == name) {
            return Err(format!("session '{name}' already exists"));
        }
        self.sessions.push(SeatSession {
            name: name.to_string(),
            gpu_granted: false,
            inputs_granted: Vec::new(),
        });
        self.record(SessionEvent::SessionCreated {
            name: name.to_string(),
        });
        println!("[seat] created session {name}");
        Ok(())
    }

    /// Switch the active session. An unknown name is an error;
    /// switching to the already-active session is a no-op, not a
    /// drop-and-reacquire — the live session must not lose its
    /// master over nothing.
    pub fn switch_session(&mut self, name: &str) -> Result<(), String> {
        if !self.sessions.iter().any(|s| s.name == name) {
            return Err(format!("unknown session '{name}'"));
        }
        if self.active_session == name {
            return Ok(());
        }
        self.deactivate_active();
        self.activate(name);
        println!("[seat] switched to session {name}");
        Ok(())
    }

    /// End a session. The default session cannot be ended — there
    /// must always be an active session to fall back to. Ending
    /// the active session deactivates it first (master dropped,
    /// inputs revoked and re-opened) and falls back to the
    /// default; ending an inactive session just removes it, since
    /// its grants were already revoked when it was deactivated.
    pub fn end_session(&mut self, name: &str) -> Result<(), String> {
        if name == DEFAULT_SESSION_NAME {
            return Err(format!(
                "cannot end the default session '{DEFAULT_SESSION_NAME}'"
            ));
        }
        let Some(pos) = self.sessions.iter().position(|s| s.name == name) else {
            return Err(format!("unknown session '{name}'"));
        };
        if self.active_session == name {
            self.deactivate_active();
            self.activate(DEFAULT_SESSION_NAME);
        }
        self.sessions.remove(pos);
        self.record(SessionEvent::SessionEnded {
            name: name.to_string(),
        });
        println!("[seat] ended session {name}");
        Ok(())
    }

    /// React to a real VT switch observed by the monitor: VT N
    /// maps to session `ttyN`. If that session exists and is not
    /// active, switch to it; if it does not exist, stay put and
    /// log — a VT with no seat session is someone else's console,
    /// not ours.
    pub fn handle_vt_change(&mut self, vt: u16) {
        self.record(SessionEvent::VtSwitchObserved { vt });
        let name = session_name_for_vt(vt);
        if self.active_session == name {
            return;
        }
        if self.sessions.iter().any(|s| s.name == name) {
            println!("[seat] VT {vt} active, switching to session {name}");
            if let Err(e) = self.switch_session(&name) {
                eprintln!("[seat] VT switch to {name} failed: {e}");
            }
        } else {
            println!(
                "[seat] VT {vt} active but no session '{name}' exists; staying on {}",
                self.active_session
            );
        }
    }

    /// Record a device grant against the active session (called
    /// on a successful device request). The record is accounting:
    /// the revoke on switch-away covers every input node,
    /// granted or not, so no stale fd can survive — the grant
    /// list is what a status command would show.
    fn grant_to_active(&mut self, device_name: &str) {
        let kind = self
            .devices
            .iter()
            .find(|d| d.name == device_name)
            .map(|d| d.kind);
        let Some(session) = self
            .sessions
            .iter_mut()
            .find(|s| s.name == self.active_session)
        else {
            return;
        };
        match kind {
            Some(DeviceKind::Gpu) => session.gpu_granted = true,
            Some(DeviceKind::Input) if !session.inputs_granted.iter().any(|n| n == device_name) => {
                session.inputs_granted.push(device_name.to_string());
            }
            _ => {}
        }
    }

    /// Poll the VT monitor (if any) and react to a switch. Called
    /// from the accept loop on a schedule; a `None` monitor or an
    /// unchanged VT is a silent no-op.
    fn check_vt(&mut self) {
        let changed = self.vt.as_mut().and_then(|monitor| monitor.poll());
        if let Some(vt) = changed {
            self.handle_vt_change(vt);
        }
    }

    /// Serve clients until `shutdown` is set. One client at a time,
    /// sequentially (the spec's shape); the poll timeout means a
    /// SIGTERM/SIGINT flag is noticed within ~100 ms. The VT
    /// monitor is polled on the same schedule (every 5th
    /// iteration). Returns after a clean [`SeatDaemon::teardown`].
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
        let mut iterations: u64 = 0;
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
            iterations += 1;
            if iterations.is_multiple_of(VT_POLL_EVERY) {
                self.check_vt();
            }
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
    fn accept_all(&mut self) {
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

    /// Serve one client: read one request line and dispatch it —
    /// a device request (kind byte + fd, or `E` + message) or a
    /// session command (`O` + message, or `E` + message). A client
    /// that disconnects mid-request just ends the connection; a
    /// bad request gets an `E` reply, never a panic.
    fn serve_client(&mut self, client: &OwnedFd) {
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
        let command = match parse_seat_command(&buf[..n]) {
            Ok(command) => command,
            Err(e) => {
                self.send_error(client, &e);
                return;
            }
        };
        match command {
            SeatCommand::Device(name) => self.serve_device(client, &name),
            SeatCommand::Create(name) => match self.create_session(&name) {
                Ok(()) => self.send_ok(client, &format!("created session {name}")),
                Err(e) => self.send_error(client, &e),
            },
            SeatCommand::Switch(name) => match self.switch_session(&name) {
                Ok(()) => self.send_ok(client, &format!("switched to session {name}")),
                Err(e) => self.send_error(client, &e),
            },
            SeatCommand::End(name) => match self.end_session(&name) {
                Ok(()) => self.send_ok(client, &format!("ended session {name}")),
                Err(e) => self.send_error(client, &e),
            },
            SeatCommand::Active => {
                let active = self.active_session.clone();
                self.send_ok(client, &active);
            }
            SeatCommand::List => {
                let list = self
                    .sessions
                    .iter()
                    .map(|s| {
                        if s.name == self.active_session {
                            format!("{}*", s.name)
                        } else {
                            s.name.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                self.send_ok(client, &list);
            }
        }
    }

    /// Serve a device request: look the device up and send the
    /// reply (kind byte + fd, or `E` + message). A successful
    /// grant is recorded against the active session.
    fn serve_device(&mut self, client: &OwnedFd, name: &str) {
        let (kind, path, available) = match self.devices.iter().find(|d| d.name == name) {
            None => {
                self.send_error(client, &format!("unknown device '{name}'"));
                return;
            }
            Some(device) => (device.kind, device.path.clone(), device.fd.is_some()),
        };
        if !available {
            self.send_error(
                client,
                &format!("device '{name}' is unavailable ({path} could not be opened)"),
            );
            return;
        }
        // The fd borrow ends at the sendmsg call, before the grant
        // recording below needs `&mut self`.
        let sent = {
            let fd = self
                .devices
                .iter()
                .find(|d| d.name == name)
                .and_then(|d| d.fd.as_ref())
                .map(|fd| fd.as_fd())
                .expect("device was available a moment ago");
            let fds = [fd];
            let mut space = [0u8; rustix::cmsg_space!(ScmRights(1))];
            let mut cmsg = SendAncillaryBuffer::new(&mut space);
            cmsg.push(SendAncillaryMessage::ScmRights(&fds));
            let kind_byte = [kind.reply_byte()];
            let payload = [IoSlice::new(&kind_byte)];
            sendmsg(client, &payload, &mut cmsg, SendFlags::empty())
        };
        match sent {
            Ok(_) => self.grant_to_active(name),
            Err(e) => eprintln!("[seat] failed to send fd for '{name}': {e}"),
        }
    }

    /// Send an `O` + message reply (no fd) for session commands.
    fn send_ok(&self, client: &OwnedFd, message: &str) {
        let mut reply = Vec::with_capacity(1 + message.len());
        reply.push(b'O');
        reply.extend_from_slice(message.as_bytes());
        if let Err(e) = rustix::io::write(client, &reply) {
            eprintln!("[seat] failed to send ok reply: {e}");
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
/// never dies over one missing node. DRM master is *not* set here:
/// the daemon sets it when a session is activated (see
/// [`SeatDaemon::set_master`]), so the event log records it.
fn open_device(name: &str, kind: DeviceKind, path: &str) -> SeatDevice {
    match rustix::fs::open(path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => {
            println!("[seat] device {name} ({}) opened", kind.as_str());
            SeatDevice {
                name: name.to_string(),
                kind,
                path: path.to_string(),
                fd: Some(fd),
                generation: 1,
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
                generation: 0,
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

    /// A unique temp path for this test process.
    fn unique_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rust-init-seat-lib-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Build a daemon in-process on a temp socket, with stand-in
    /// devices (`/dev/null` as the GPU, a temp file as an input
    /// node) and VT detection off — the tests drive VT changes by
    /// hand through `handle_vt_change`.
    fn test_daemon(socket: &std::path::Path, input: &std::path::Path) -> SeatDaemon {
        SeatDaemon::new(SeatConfig {
            socket_path: socket.to_str().unwrap().to_string(),
            gpu_path: "/dev/null".to_string(),
            input_paths: vec![input.to_str().unwrap().to_string()],
            console_path: None,
        })
        .expect("test daemon starts")
    }

    /// Assert `expected` appears in `events` in order (not
    /// necessarily consecutively).
    fn assert_subsequence(events: &[SessionEvent], expected: &[SessionEvent]) {
        let mut at = 0;
        for want in expected {
            let found = events[at..].iter().position(|got| got == want);
            match found {
                Some(i) => at += i + 1,
                None => panic!("expected {want:?} in order after {at} events; got: {events:?}"),
            }
        }
    }

    #[test]
    fn session_command_parsing() {
        assert_eq!(
            parse_seat_command(b"gpu\n").unwrap(),
            SeatCommand::Device("gpu".to_string())
        );
        assert_eq!(
            parse_seat_command(b"input0\n").unwrap(),
            SeatCommand::Device("input0".to_string())
        );
        assert_eq!(
            parse_seat_command(b"switch tty1\n").unwrap(),
            SeatCommand::Switch("tty1".to_string())
        );
        assert_eq!(
            parse_seat_command(b"create compositor\n").unwrap(),
            SeatCommand::Create("compositor".to_string())
        );
        assert_eq!(
            parse_seat_command(b"end tty1\n").unwrap(),
            SeatCommand::End("tty1".to_string())
        );
        assert_eq!(
            parse_seat_command(b"session\n").unwrap(),
            SeatCommand::Active
        );
        assert_eq!(
            parse_seat_command(b"sessions\n").unwrap(),
            SeatCommand::List
        );
        // Malformed commands are errors, never guesses.
        for bad in [
            &b""[..],
            b"switch\n",
            b"switch a b\n",
            b"create\n",
            b"end\n",
            b"session extra\n",
            b"sessions extra\n",
            b"switch two words\n",
            b"gpu extra\n",
            &[0xff, 0xfe],
        ] {
            assert!(parse_seat_command(bad).is_err(), "should reject {bad:?}");
        }
        let long = vec![b'x'; MAX_REQUEST_BYTES + 1];
        assert!(parse_seat_command(&long).is_err());
    }

    #[test]
    fn session_names_are_validated() {
        assert!(valid_session_name("tty1").is_ok());
        assert!(valid_session_name("seat0").is_ok());
        assert!(valid_session_name("").is_err());
        assert!(valid_session_name("two words").is_err());
        assert!(valid_session_name(&"x".repeat(33)).is_err());
    }

    #[test]
    fn daemon_starts_with_default_session() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let daemon = test_daemon(&socket, &input);
        assert_eq!(daemon.active_session(), "seat0");
        assert_eq!(daemon.session_names(), vec!["seat0".to_string()]);
        assert!(daemon.is_available("gpu"));
        assert!(daemon.is_available("input0"));
        // The default session is made DRM master at startup — on
        // /dev/null that fails (ENOTTY), so the event is recorded
        // as degraded, not missing.
        assert_subsequence(
            daemon.events(),
            &[
                SessionEvent::SessionCreated {
                    name: "seat0".to_string(),
                },
                SessionEvent::SessionActivated {
                    name: "seat0".to_string(),
                },
                SessionEvent::MasterSet {
                    session: "seat0".to_string(),
                    ok: false,
                },
            ],
        );
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn switch_revokes_and_reopens_inputs() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let mut daemon = test_daemon(&socket, &input);
        // seat0 holds both devices before the switch.
        daemon.grant_to_active("gpu");
        daemon.grant_to_active("input0");
        assert!(daemon.session("seat0").unwrap().gpu_granted);
        assert_eq!(
            daemon.session("seat0").unwrap().inputs_granted,
            vec!["input0".to_string()]
        );
        assert_eq!(daemon.device_generation("input0"), Some(1));

        daemon.create_session("tty1").unwrap();
        daemon.switch_session("tty1").unwrap();
        assert_eq!(daemon.active_session(), "tty1");

        // The full transition, in order: master dropped, inputs
        // revoked and re-opened fresh, master set for the new
        // session. Every ioctl is degraded on the stand-ins, and
        // every one is recorded as such.
        assert_subsequence(
            daemon.events(),
            &[
                SessionEvent::MasterDropped {
                    session: "seat0".to_string(),
                    ok: false,
                },
                SessionEvent::InputRevoked {
                    device: "input0".to_string(),
                    ok: false,
                },
                SessionEvent::InputReopened {
                    device: "input0".to_string(),
                    generation: 2,
                },
                SessionEvent::MasterSet {
                    session: "tty1".to_string(),
                    ok: false,
                },
            ],
        );
        // The old session's grants are dead and cleared; the input
        // node is open again (fresh description) for the new
        // session to be served.
        assert!(!daemon.session("seat0").unwrap().gpu_granted);
        assert!(daemon.session("seat0").unwrap().inputs_granted.is_empty());
        assert_eq!(daemon.device_generation("input0"), Some(2));
        assert!(daemon.is_available("input0"));

        // Switching back re-opens the input node a second time.
        daemon.switch_session("seat0").unwrap();
        assert_eq!(daemon.device_generation("input0"), Some(3));
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn switch_to_unknown_session_errors() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let mut daemon = test_daemon(&socket, &input);
        let err = daemon.switch_session("nope").unwrap_err();
        assert!(err.contains("unknown session"), "error: {err}");
        assert_eq!(daemon.active_session(), "seat0");
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn create_duplicate_and_end_default_fail() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let mut daemon = test_daemon(&socket, &input);
        daemon.create_session("tty1").unwrap();
        let err = daemon.create_session("tty1").unwrap_err();
        assert!(err.contains("already exists"), "error: {err}");
        let err = daemon.create_session("two words").unwrap_err();
        assert!(err.contains("whitespace"), "error: {err}");
        let err = daemon.end_session("seat0").unwrap_err();
        assert!(err.contains("cannot end the default"), "error: {err}");
        let err = daemon.end_session("nope").unwrap_err();
        assert!(err.contains("unknown session"), "error: {err}");
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn end_active_session_falls_back_to_default() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let mut daemon = test_daemon(&socket, &input);
        daemon.create_session("tty1").unwrap();
        daemon.switch_session("tty1").unwrap();
        daemon.end_session("tty1").unwrap();
        assert_eq!(daemon.active_session(), "seat0");
        assert_eq!(daemon.session_names(), vec!["seat0".to_string()]);
        assert!(daemon.events().contains(&SessionEvent::SessionEnded {
            name: "tty1".to_string()
        }));
        // Ending an inactive session just removes it.
        daemon.create_session("tty2").unwrap();
        daemon.end_session("tty2").unwrap();
        assert_eq!(daemon.session_names(), vec!["seat0".to_string()]);
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn no_op_switch_changes_nothing() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let mut daemon = test_daemon(&socket, &input);
        let before = daemon.events().len();
        daemon.switch_session("seat0").unwrap();
        assert_eq!(
            daemon.events().len(),
            before,
            "no-op switch must not drop master"
        );
        assert!(!daemon
            .events()
            .iter()
            .any(|e| matches!(e, SessionEvent::MasterDropped { .. })));
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn vt_change_maps_to_tty_session() {
        let socket = unique_path("sock");
        let input = unique_path("input");
        std::fs::write(&input, "bytes\n").unwrap();
        let mut daemon = test_daemon(&socket, &input);
        assert_eq!(session_name_for_vt(2), "tty2");
        daemon.create_session("tty2").unwrap();
        // VT 2 lands on session tty2.
        daemon.handle_vt_change(2);
        assert_eq!(daemon.active_session(), "tty2");
        assert!(daemon
            .events()
            .contains(&SessionEvent::VtSwitchObserved { vt: 2 }));
        // VT 9 has no session: stay put, log, do not create one.
        daemon.handle_vt_change(9);
        assert_eq!(daemon.active_session(), "tty2");
        assert_eq!(
            daemon.session_names(),
            vec!["seat0".to_string(), "tty2".to_string()]
        );
        // VT 1 has no session either (seat0 is not tty1).
        daemon.handle_vt_change(1);
        assert_eq!(daemon.active_session(), "tty2");
        drop(daemon);
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn vt_monitor_unavailable_without_console() {
        // No console node at all: unavailable, poll says nothing.
        let mut monitor = VtMonitor::new("/nonexistent/rust-init-test-console");
        assert!(!monitor.available());
        assert_eq!(monitor.poll(), None);
        // /dev/null opens fine but is not a VT: the first poll
        // fails VT_GETSTATE and disables the monitor.
        let mut monitor = VtMonitor::new("/dev/null");
        assert!(monitor.available());
        assert_eq!(monitor.poll(), None);
        assert!(!monitor.available());
        assert_eq!(monitor.poll(), None);
    }

    #[test]
    fn vt_monitor_fake_reports_changes() {
        let mut monitor = VtMonitor::fake(1);
        assert_eq!(monitor.poll(), None);
        monitor.inject(2);
        assert_eq!(monitor.poll(), Some(2));
        assert_eq!(monitor.poll(), None);
        monitor.inject(2);
        assert_eq!(monitor.poll(), None);
        monitor.inject(3);
        assert_eq!(monitor.poll(), Some(3));
    }
}
