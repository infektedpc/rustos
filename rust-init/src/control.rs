//! Unix-domain control socket server (spec Part 1 item 4: initctl).
//!
//! A `ControlServer` owns a non-blocking `UnixListener` plus one
//! `Connection` per accepted client, all registered with the same
//! `polling` event loop as signalfd — no new threads, no tokio.
//! Each client sends one length-prefixed postcard request, gets one
//! reply, and the connection closes.
//!
//! The server never panics and never dies on a bad client: a frame
//! that claims an absurd length, a payload that does not decode, a
//! wrong protocol version, or an unknown service all produce an
//! `Err` reply (or a silent close if the client went away
//! mid-frame). A slow client cannot stall the loop: reads and writes
//! are non-blocking and each connection carries its own incremental
//! state, so the loop keeps serving signals and restarts.
//!
//! Poller keys: the listener uses [`CONTROL_LISTENER_KEY`];
//! connections are numbered from `CONNECTION_KEY_BASE` upward.

use crate::protocol::{self, ResponseMsg};
use crate::supervisor::Supervisor;
use polling::{Event, Poller};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// Default socket path. PID 1 creates the parent directory if it
/// does not exist; the path is overridable with `--socket` (the
/// tests use a temp dir).
pub const DEFAULT_SOCKET_PATH: &str = "/run/rust-init.sock";

/// Poller key for the listener socket.
pub const CONTROL_LISTENER_KEY: usize = 2;

/// First poller key handed to a client connection.
const CONNECTION_KEY_BASE: usize = 1000;

/// How much to read per `read()` call on a client connection.
const READ_CHUNK: usize = 4096;

/// One accepted client connection: incremental, non-blocking frame
/// reader plus reply writer. One command per connection.
struct Connection {
    stream: UnixStream,
    /// Bytes read so far (4-byte header + partial body).
    read_buf: Vec<u8>,
    /// Body length once the header has been parsed.
    body_len: Option<usize>,
    /// Reply frame bytes still to write.
    write_buf: Vec<u8>,
    /// Bytes of `write_buf` already written.
    write_off: usize,
}

impl Connection {
    fn new(stream: UnixStream) -> Self {
        Connection {
            stream,
            read_buf: Vec::new(),
            body_len: None,
            write_buf: Vec::new(),
            write_off: 0,
        }
    }

    /// True when a reply is queued and not yet fully written.
    fn wants_write(&self) -> bool {
        self.write_off < self.write_buf.len()
    }

    /// Queue a reply frame for writing.
    fn queue_reply(&mut self, resp: &ResponseMsg) {
        match protocol::encode_frame(resp) {
            Ok(frame) => {
                self.write_buf = frame;
                self.write_off = 0;
            }
            Err(e) => {
                // Encoding our own reply types cannot fail in
                // practice (all owned data); if it ever did, drop
                // the connection rather than hang the client.
                eprintln!("[init] initctl: failed to encode reply: {e}");
                self.write_buf.clear();
                self.write_off = 0;
            }
        }
    }

    /// Try to read a complete request frame and, if one is ready,
    /// dispatch it and queue the reply. Returns `true` only when
    /// the connection is dead (EOF or a read error) and should be
    /// closed; a queued reply is flushed by `on_writable`, not
    /// dropped here.
    fn on_readable(&mut self, supervisor: &mut Supervisor) -> bool {
        let mut chunk = [0u8; READ_CHUNK];
        loop {
            // One command per connection: once a reply is queued,
            // stop reading — the reply is flushed, then the
            // connection closes.
            if self.wants_write() {
                return false;
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return true, // Client closed the connection.
                Ok(n) => {
                    self.read_buf.extend_from_slice(&chunk[..n]);
                    self.try_dispatch(supervisor);
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("[init] initctl: client read error: {e}");
                    return true;
                }
            }
        }
    }

    /// If `read_buf` holds a complete frame, dispatch it and queue
    /// the reply. A bad length or an undecodable payload queues an
    /// `Err` reply instead of killing the server.
    fn try_dispatch(&mut self, supervisor: &mut Supervisor) {
        if self.body_len.is_none() && self.read_buf.len() >= 4 {
            let header: [u8; 4] = self.read_buf[..4].try_into().unwrap();
            match protocol::parse_frame_len(&header) {
                Ok(len) => self.body_len = Some(len),
                Err(e) => {
                    self.queue_reply(&ResponseMsg::err(e));
                    return;
                }
            }
        }
        if let Some(len) = self.body_len {
            if self.read_buf.len() >= 4 + len {
                let payload = self.read_buf[4..4 + len].to_vec();
                let resp = match protocol::decode_request(&payload) {
                    Ok(req) => supervisor.handle_command(&req),
                    Err(e) => ResponseMsg::err(format!("invalid request: {e}")),
                };
                self.queue_reply(&resp);
            }
        }
    }

    /// Try to flush the queued reply. Returns `true` when the reply
    /// is fully written (the caller closes the connection) or when a
    /// write error makes the connection useless; `false` when more
    /// writable events are needed.
    fn on_writable(&mut self) -> bool {
        while self.write_off < self.write_buf.len() {
            match self.stream.write(&self.write_buf[self.write_off..]) {
                Ok(0) => return true, // Closed underneath us.
                Ok(n) => self.write_off += n,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("[init] initctl: client write error: {e}");
                    return true;
                }
            }
        }
        true
    }
}

/// The control socket server: listener + live connections.
pub struct ControlServer {
    listener: UnixListener,
    path: String,
    connections: HashMap<usize, Connection>,
    next_key: usize,
}

impl ControlServer {
    /// Bind the socket at `path`, creating the parent directory if
    /// needed and removing a stale socket file from a previous run.
    /// The listener is non-blocking; the caller registers it with
    /// the poller via [`ControlServer::register`].
    pub fn bind(path: &str) -> io::Result<Self> {
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // A stale socket file from an unclean shutdown would make
        // bind fail; the path is ours, so removing it is safe.
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(ControlServer {
            listener,
            path: path.to_string(),
            connections: HashMap::new(),
            next_key: CONNECTION_KEY_BASE,
        })
    }

    /// Socket path this server is listening on.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Register the listener with the poller. Call once, after
    /// `bind`.
    pub fn register(&self, poller: &Poller) -> io::Result<()> {
        // `polling::Poller::add` is unsafe: the fd must stay valid
        // while registered. The listener lives in `self`, which
        // outlives the event loop, so this holds.
        unsafe { poller.add(&self.listener, Event::readable(CONTROL_LISTENER_KEY)) }
    }

    /// Accept every pending client and register each with the
    /// poller. Call when the listener fires. Accepts until
    /// `WouldBlock`; a client that fails to register is dropped.
    pub fn accept(&mut self, poller: &Poller) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let key = self.next_key;
                    self.next_key += 1;
                    let conn = Connection::new(stream);
                    match unsafe { poller.add(&conn.stream, Event::readable(key)) } {
                        Ok(()) => {
                            self.connections.insert(key, conn);
                        }
                        Err(e) => eprintln!("[init] initctl: failed to register client: {e}"),
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("[init] initctl: accept error: {e}");
                    break;
                }
            }
        }
        // The poller is oneshot by default: re-arm the listener.
        let _ = poller.modify(&self.listener, Event::readable(CONTROL_LISTENER_KEY));
    }

    /// Service one client connection after a poller event. `ev` is
    /// the event that fired for `key`. Returns nothing; finished
    /// connections are removed from the poller and dropped.
    pub fn service(
        &mut self,
        poller: &Poller,
        key: usize,
        ev: &Event,
        supervisor: &mut Supervisor,
    ) {
        let Some(conn) = self.connections.get_mut(&key) else {
            return;
        };
        let mut close = false;
        if ev.readable && !conn.wants_write() {
            close = conn.on_readable(supervisor);
        }
        if !close && (ev.writable || conn.wants_write()) {
            close = conn.on_writable();
        }
        if close {
            self.remove(poller, key);
        } else {
            // Re-arm: readable always, writable too while a reply
            // is still being flushed.
            let interest = Event::new(key, true, conn.wants_write());
            let _ = poller.modify(&conn.stream, interest);
        }
    }

    /// Remove a connection from the poller and drop it.
    fn remove(&mut self, poller: &Poller, key: usize) {
        if let Some(conn) = self.connections.remove(&key) {
            let _ = poller.delete(&conn.stream);
        }
    }

    /// Is `key` one of this server's connection keys?
    pub fn is_connection(&self, key: usize) -> bool {
        self.connections.contains_key(&key)
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        // Take the socket file with us on a clean shutdown so a
        // stale file never blocks the next bind.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Read one framed reply off a connected client stream. Shared by
/// the `initctl` binary and the tests.
pub fn read_reply_frame(stream: &mut UnixStream) -> io::Result<ResponseMsg> {
    let mut header = [0u8; 4];
    read_exact(stream, &mut header)?;
    let len = protocol::parse_frame_len(&header)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut payload = vec![0u8; len];
    read_exact(stream, &mut payload)?;
    protocol::decode_response(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid reply: {e}")))
}

fn read_exact(stream: &mut UnixStream, buf: &mut [u8]) -> io::Result<()> {
    let mut off = 0;
    while off < buf.len() {
        match stream.read(&mut buf[off..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed the connection",
                ));
            }
            Ok(n) => off += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
