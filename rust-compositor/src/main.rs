//! `rust-compositor` — the RustOS compositor binary, first slice.
//!
//! Spawned by the supervisor with `SeatAccess(gpu)` +
//! `SeatAccess(input0)`, so it receives the GPU fd on fd 3 and
//! the input fd on fd 4 (see the crate README for the contract).
//! It modesets the display, renders the first frame with wgpu,
//! and reads evdev input in a frame loop until killed.
//!
//! Flags:
//!   --gpu-fd <n>       GPU fd number (default 3)
//!   --input-fd <n>     input fd number (default 4)
//!   --seat-socket <p>  seat socket for input re-requests
//!                      (default /run/seat.sock)
//!   --mock             run the mock backend (headless; the
//!                      display is recorded, not shown) — for
//!                      dev hosts without DRM
//!   --frames <n>       exit after N frames (smoke tests)
//!   --wayland          serve Wayland clients on the default
//!                      socket ($XDG_RUNTIME_DIR/wayland-0, or
//!                      /run/wayland-0 when unset)
//!   --wayland-socket <p>
//!                      serve Wayland clients on this socket
//!                      instead of the default
//!   --help

use rust_compositor::compositor::take_passed_fd;
use rust_compositor::{default_socket_path, Compositor, MockBackend, RealBackend};

fn usage() -> ! {
    eprintln!("usage: rust-compositor [--gpu-fd <n>] [--input-fd <n>] [--seat-socket <path>] [--mock] [--frames <n>] [--wayland] [--wayland-socket <path>]");
    std::process::exit(2);
}

fn main() {
    let mut gpu_fd_num = 3i32;
    let mut input_fd_num = 4i32;
    let mut seat_socket = "/run/seat.sock".to_string();
    let mut mock = false;
    let mut frames: Option<u64> = None;
    let mut wayland_socket: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--gpu-fd" => {
                gpu_fd_num = args
                    .next()
                    .unwrap_or_else(|| usage())
                    .parse()
                    .unwrap_or_else(|_| usage());
            }
            "--input-fd" => {
                input_fd_num = args
                    .next()
                    .unwrap_or_else(|| usage())
                    .parse()
                    .unwrap_or_else(|_| usage());
            }
            "--seat-socket" => {
                seat_socket = args.next().unwrap_or_else(|| usage());
            }
            "--mock" => mock = true,
            "--frames" => {
                frames = Some(
                    args.next()
                        .unwrap_or_else(|| usage())
                        .parse()
                        .unwrap_or_else(|_| usage()),
                );
            }
            "--wayland" => {
                wayland_socket = Some(default_socket_path());
            }
            "--wayland-socket" => {
                wayland_socket = Some(args.next().unwrap_or_else(|| usage()));
            }
            "--help" | "-h" => usage(),
            other => {
                println!("[compositor] Ignoring unknown argument: {other}");
            }
        }
    }

    let gpu_fd = match take_passed_fd(gpu_fd_num, "gpu") {
        Ok(fd) => Some(fd),
        Err(e) => {
            eprintln!("[compositor] {e}");
            std::process::exit(1);
        }
    };
    let input_fd = match take_passed_fd(input_fd_num, "input") {
        Ok(fd) => Some(fd),
        Err(e) => {
            eprintln!("[compositor] {e}");
            std::process::exit(1);
        }
    };

    if mock {
        let backend = MockBackend::default();
        let mut comp = match Compositor::new(
            backend,
            gpu_fd,
            input_fd,
            Some(seat_socket),
            wayland_socket.clone(),
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[compositor] {e}");
                std::process::exit(1);
            }
        };
        println!("[compositor] running mock backend (headless)");
        if let Err(e) = comp.run(frames) {
            eprintln!("[compositor] {e}");
            std::process::exit(1);
        }
        println!("[compositor] presented {} frame(s)", comp.presented);
    } else {
        let backend = RealBackend::new();
        let mut comp = match Compositor::new(
            backend,
            gpu_fd,
            input_fd,
            Some(seat_socket),
            wayland_socket.clone(),
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[compositor] {e}");
                std::process::exit(1);
            }
        };
        if let Err(e) = comp.run(frames) {
            eprintln!("[compositor] {e}");
            std::process::exit(1);
        }
    }
}
