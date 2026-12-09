//! `initctl` — command-line client for the `rust-init` control
//! socket (spec Part 1 item 4).
//!
//! ```text
//! initctl [--socket <path>] start <name>
//! initctl [--socket <path>] stop <name>
//! initctl [--socket <path>] restart <name>
//! initctl [--socket <path>] status
//! ```
//!
//! One command per invocation: connect, send one length-prefixed
//! postcard request, print the reply, exit. Exit code 0 on success;
//! non-zero with the server's error message on stderr when the
//! server answers `Err` or cannot be reached. `status` prints one
//! line per service:
//!
//! ```text
//! sleeper running pid=1234 restarts=0 last_exit=- waiting_on=-
//! compositor waiting pid=- restarts=0 last_exit=- waiting_on=seat-manager
//!
//! `waiting_on` names the dependencies a waiting service is
//! blocked on (`-` when it waits for nothing — a service waiting
//! out its crash-loop delay, or one that is running or stopped).

use rust_init::control::{read_reply_frame, DEFAULT_SOCKET_PATH};
use rust_init::protocol::{encode_frame, Command, RequestMsg, Response};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// How long to wait for the server to answer before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

fn usage() -> ! {
    eprintln!(
        "usage: initctl [--socket <path>] <start|stop|restart> <name>\n       initctl [--socket <path>] status"
    );
    std::process::exit(2);
}

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("initctl: {message}");
    std::process::exit(1);
}

fn main() {
    // Minimal argument parsing: an optional `--socket <path>` first,
    // then the command.
    let mut socket_path = DEFAULT_SOCKET_PATH.to_string();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() >= 2 && args[0] == "--socket" {
        socket_path = args.remove(1);
        args.remove(0);
    }
    if args.is_empty() {
        usage();
    }
    let command = match args[0].as_str() {
        "start" | "stop" | "restart" => {
            if args.len() != 2 {
                usage();
            }
            let name = args[1].clone();
            match args[0].as_str() {
                "start" => Command::Start { name },
                "stop" => Command::Stop { name },
                _ => Command::Restart { name },
            }
        }
        "status" => {
            if args.len() != 1 {
                usage();
            }
            Command::Status
        }
        other => {
            eprintln!("initctl: unknown command '{other}'");
            usage();
        }
    };

    let mut stream = match UnixStream::connect(&socket_path) {
        Ok(s) => s,
        Err(e) => fail(format!("cannot connect to {socket_path}: {e}")),
    };
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        fail("cannot set socket timeouts");
    }
    let frame = match encode_frame(&RequestMsg::new(command)) {
        Ok(f) => f,
        Err(e) => fail(format!("cannot encode request: {e}")),
    };
    if let Err(e) = stream.write_all(&frame) {
        fail(format!("cannot send request: {e}"));
    }
    let reply = match read_reply_frame(&mut stream) {
        Ok(r) => r,
        Err(e) => fail(format!("cannot read reply: {e}")),
    };
    if reply.version != rust_init::protocol::PROTOCOL_VERSION {
        fail(format!(
            "server speaks protocol version {}, expected {}",
            reply.version,
            rust_init::protocol::PROTOCOL_VERSION
        ));
    }
    match reply.result {
        Response::Ok => {}
        Response::Err { message } => fail(message),
        Response::Status { services } => {
            let stdout = io::stdout();
            let mut out = stdout.lock();
            for svc in services {
                let pid = svc
                    .pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let last_exit = svc.last_exit.as_deref().unwrap_or("-");
                let waiting_on = if svc.waiting_on.is_empty() {
                    "-".to_string()
                } else {
                    svc.waiting_on.join(",")
                };
                let _ = writeln!(
                    out,
                    "{} {} pid={} restarts={} last_exit={} waiting_on={}",
                    svc.name,
                    svc.state.as_str(),
                    pid,
                    svc.restarts,
                    last_exit,
                    waiting_on
                );
            }
        }
    }
}
