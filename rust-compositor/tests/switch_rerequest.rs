//! The session-switch re-request, end to end (minus the kernel
//! revoke, which is the seat daemon's job and is already tested
//! in rust-init): a fake seat server that answers `session` and
//! serves `input0` fds, a compositor that starts on the first
//! input fd, then a session change that must make the compositor
//! re-request and read from the second input fd.
//!
//! The fake seat serves a different input file on each `input0`
//! request, so the test can tell the two fds apart by the key
//! events they carry.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_compositor::{Compositor, MockBackend};

fn event_bytes(code: u16, value: i32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[16..18].copy_from_slice(&1u16.to_ne_bytes()); // EV_KEY
    b[18..20].copy_from_slice(&code.to_ne_bytes());
    b[20..24].copy_from_slice(&value.to_ne_bytes());
    b
}

/// A minimal seat server: answers `session` with the current
/// session name and serves `input0` from a different file on each
/// request (file A the first time, file B after that).
struct FakeSeat {
    socket_path: String,
    session: Arc<Mutex<String>>,
    input_requests: Arc<Mutex<u32>>,
    input_a: String,
    input_b: String,
    stop: Arc<AtomicBool>,
}

impl FakeSeat {
    fn run(&self) {
        use rustix::io::IoSlice;
        use rustix::net::{
            accept, bind_unix, listen, sendmsg, socket, AddressFamily, SendAncillaryBuffer,
            SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketType,
        };

        let listener =
            socket(AddressFamily::UNIX, SocketType::SEQPACKET, None).expect("fake seat socket");
        bind_unix(
            &listener,
            &SocketAddrUnix::new(&self.socket_path).expect("fake seat addr"),
        )
        .expect("fake seat bind");
        listen(&listener, 8).expect("fake seat listen");
        let flags = rustix::fs::fcntl_getfl(&listener).expect("fake seat flags");
        rustix::fs::fcntl_setfl(&listener, flags | rustix::fs::OFlags::NONBLOCK)
            .expect("fake seat nonblock");

        let mut buf = [0u8; 256];
        while !self.stop.load(Ordering::Relaxed) {
            let client = match accept(&listener) {
                Ok(c) => c,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            };
            let n = match rustix::io::read(&client, &mut buf) {
                Ok(n) => n,
                Err(_) => continue,
            };
            let req = String::from_utf8_lossy(&buf[..n]).trim().to_string();
            if req == "session" {
                let name = self.session.lock().unwrap().clone();
                let mut reply = vec![b'O'];
                reply.extend_from_slice(name.as_bytes());
                let _ = rustix::io::write(&client, &reply);
            } else if req == "input0" {
                let mut count = self.input_requests.lock().unwrap();
                *count += 1;
                let path = if *count == 1 {
                    &self.input_a
                } else {
                    &self.input_b
                };
                let file = std::fs::File::open(path).expect("fake seat input file");
                let fds = [file.as_fd()];
                let mut space = [0u8; rustix::cmsg_space!(ScmRights(1))];
                let mut cmsg = SendAncillaryBuffer::new(&mut space);
                cmsg.push(SendAncillaryMessage::ScmRights(&fds));
                let payload = [IoSlice::new(b"I")];
                let _ = sendmsg(&client, &payload, &mut cmsg, SendFlags::empty());
            } else {
                let _ = rustix::io::write(&client, b"Eunknown device");
            }
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[test]
fn session_change_makes_compositor_rerequest_inputs() {
    let tag = format!("rust-compositor-switch-{}", std::process::id());
    let dir = std::env::temp_dir().join(&tag);
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("seat.sock").to_string_lossy().into_owned();
    let input_a = dir.join("input-a");
    let input_b = dir.join("input-b");
    // File A carries KEY_A (30), file B carries KEY_B (48).
    std::fs::write(&input_a, event_bytes(30, 1)).unwrap();
    std::fs::write(&input_b, event_bytes(48, 1)).unwrap();

    let seat = Arc::new(FakeSeat {
        socket_path: socket_path.clone(),
        session: Arc::new(Mutex::new("seat0".to_string())),
        input_requests: Arc::new(Mutex::new(0)),
        input_a: input_a.to_string_lossy().into_owned(),
        input_b: input_b.to_string_lossy().into_owned(),
        stop: Arc::new(AtomicBool::new(false)),
    });
    let server = {
        let seat = Arc::clone(&seat);
        std::thread::spawn(move || seat.run())
    };
    // Let the server bind before the compositor connects.
    std::thread::sleep(Duration::from_millis(100));

    // The supervisor's job, done by hand: ask the seat for the
    // first input fd and hand it to the compositor on fd 4.
    let link = rust_compositor::SeatLink::new(socket_path.clone());
    let first_input: OwnedFd = link.request_input("input0").expect("first input fd");
    let mut comp = Compositor::new(
        MockBackend::default(),
        None,
        Some(first_input),
        Some(socket_path.clone()),
        None,
    )
    .unwrap();
    comp.set_frame_interval(Duration::from_millis(0));
    comp.set_session_interval(Duration::from_millis(20));

    // Step: the compositor reads KEY_A off the first input fd.
    comp.step();
    assert!(
        comp.handled_keys.iter().any(|k| k.code == 30),
        "expected KEY_A from the first input fd, got {:?}",
        comp.handled_keys
    );
    assert_eq!(*seat.input_requests.lock().unwrap(), 1);

    // The seat switches sessions. The next session poll must
    // notice, re-request input0, and read KEY_B off the second
    // input fd.
    *seat.session.lock().unwrap() = "tty1".to_string();
    let mut saw_b = false;
    for _ in 0..50 {
        comp.step();
        std::thread::sleep(Duration::from_millis(10));
        if comp.handled_keys.iter().any(|k| k.code == 48) {
            saw_b = true;
            break;
        }
    }
    assert!(saw_b, "compositor never read KEY_B after the switch");
    assert_eq!(*seat.input_requests.lock().unwrap(), 2);
    assert!(
        comp.presented >= 1,
        "frames kept presenting across the switch"
    );

    seat.stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
