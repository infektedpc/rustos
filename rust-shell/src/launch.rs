//! Talking to the supervisor: the launch action.
//!
//! The shell never forks services itself. Launching means
//! sending `Start` to PID 1 over the initctl control socket
//! (the same length-prefixed postcard protocol `initctl` speaks
//! — see `rust_init::protocol`), and reading the app list means
//! sending `Status`. Both are one-shot connections with a 5 s
//! timeout, mirroring the `initctl` binary.
//!
//! The app list comes from `Status` when the supervisor answers
//! (the real source of truth — names *and* states). When the
//! supervisor cannot be reached, the shell falls back to the
//! names in a `--manifest` file (states unknown), and when there
//! is no manifest either, the list is empty and the status line
//! says so. A failed launch is never hidden: the supervisor's
//! error lands in the status line.

use rust_init::control::{read_reply_frame, DEFAULT_SOCKET_PATH};
use rust_init::protocol::{
    encode_frame, Command, RequestMsg, Response, ServiceStatus, PROTOCOL_VERSION,
};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::ui::{AppEntry, AppState};

/// How long to wait for the supervisor to answer one command.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// One command to the supervisor, on a fresh connection.
fn send_command(socket_path: &str, command: Command) -> Result<Response, String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("cannot connect to {socket_path}: {e}"))?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("cannot set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("cannot set write timeout: {e}"))?;
    let frame = encode_frame(&RequestMsg::new(command))
        .map_err(|e| format!("cannot encode request: {e}"))?;
    stream
        .write_all(&frame)
        .map_err(|e| format!("cannot send request: {e}"))?;
    let reply = read_reply_frame(&mut stream).map_err(|e| format!("cannot read reply: {e}"))?;
    if reply.version != PROTOCOL_VERSION {
        return Err(format!(
            "supervisor speaks protocol version {}, expected {PROTOCOL_VERSION}",
            reply.version
        ));
    }
    Ok(reply.result)
}

/// A client for the supervisor's control socket.
pub struct SupervisorClient {
    socket_path: String,
}

impl SupervisorClient {
    pub fn new(socket_path: impl Into<String>) -> Self {
        SupervisorClient {
            socket_path: socket_path.into(),
        }
    }

    pub fn default_socket() -> Self {
        SupervisorClient::new(DEFAULT_SOCKET_PATH)
    }

    /// The full status list from the supervisor.
    pub fn status(&self) -> Result<Vec<ServiceStatus>, String> {
        match send_command(&self.socket_path, Command::Status)? {
            Response::Status { services } => Ok(services),
            Response::Err { message } => Err(message),
            Response::Ok => Err("status answered Ok, expected a service list".to_string()),
        }
    }

    /// Ask the supervisor to start `name`. `Ok` means the
    /// supervisor accepted the start (the service may still be
    /// waiting on its own dependencies — check `status` for the
    /// real state).
    pub fn start(&self, name: &str) -> Result<(), String> {
        match send_command(
            &self.socket_path,
            Command::Start {
                name: name.to_string(),
            },
        )? {
            Response::Ok => Ok(()),
            Response::Err { message } => Err(message),
            Response::Status { .. } => Err("start answered with a status list".to_string()),
        }
    }
}

/// The app list from a live status query (names + states).
pub fn apps_from_status(services: Vec<ServiceStatus>) -> Vec<AppEntry> {
    services
        .into_iter()
        .map(|s| {
            let state = match s.state {
                rust_init::protocol::ServiceState::Running => AppState::Running,
                rust_init::protocol::ServiceState::Stopped => AppState::Stopped,
                rust_init::protocol::ServiceState::Waiting => AppState::Waiting,
            };
            AppEntry::new(s.name, state)
        })
        .collect()
}

/// The app list from a manifest file (names only — states
/// unknown until the supervisor answers).
pub fn apps_from_manifest(path: &str) -> Result<Vec<AppEntry>, String> {
    let manifest =
        rust_init::Manifest::from_file(path).map_err(|e| format!("cannot load manifest: {e}"))?;
    Ok(manifest
        .service
        .iter()
        .map(|s| AppEntry::new(s.name.clone(), AppState::Unknown))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_init::manifest::RestartPolicy;
    use rust_init::supervisor::{ServiceConfig, Supervisor};

    fn config(name: &str) -> ServiceConfig {
        ServiceConfig {
            name: name.to_string(),
            exec: "/bin/sleep".to_string(),
            args: vec!["60".to_string()],
            restart: RestartPolicy::Never,
            after: vec![],
            ready_socket: None,
            capabilities: vec![],
        }
    }

    /// Drive a real supervisor + control server in a thread, the
    /// way the `rust-init` binary does: a poller, the listener,
    /// `pump()` for reaping. Returns the socket path and a stop
    /// flag; the caller must set the flag and join the thread.
    fn run_supervisor(
        socket_path: &str,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use rust_init::control::{ControlServer, CONTROL_LISTENER_KEY};
        let socket_path = socket_path.to_string();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let path = socket_path.clone();
        let handle = std::thread::spawn(move || {
            let mut sup = Supervisor::new(vec![config("sleeper"), config("quiet")]);
            let mut control = ControlServer::bind(&path).unwrap();
            let poller = polling::Poller::new().unwrap();
            control.register(&poller).unwrap();
            let mut events = polling::Events::new();
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = poller.wait(&mut events, Some(Duration::from_millis(20)));
                for ev in events.iter() {
                    if ev.key == CONTROL_LISTENER_KEY {
                        control.accept(&poller);
                    } else if control.is_connection(ev.key) {
                        control.service(&poller, ev.key, &ev, &mut sup);
                    }
                }
                events.clear();
                sup.pump();
            }
            sup.shutdown();
        });
        // Wait for the socket file to appear.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::path::Path::new(&socket_path).exists() {
            if std::time::Instant::now() > deadline {
                panic!("supervisor socket never appeared");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        (stop, handle)
    }

    #[test]
    fn status_and_start_round_trip_over_the_real_socket() {
        let socket_path = format!("/tmp/rust-shell-test-{}.sock", std::process::id());
        let (stop, handle) = run_supervisor(&socket_path);
        let client = SupervisorClient::new(&socket_path);
        // Both services start stopped (no spawn_all in the
        // harness — the supervisor owns them but has not started
        // them).
        let apps = apps_from_status(client.status().unwrap());
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].name, "sleeper");
        assert_eq!(apps[0].state, AppState::Stopped);
        // Launch one: the supervisor really starts it.
        client.start("sleeper").unwrap();
        let apps = apps_from_status(client.status().unwrap());
        assert_eq!(apps[0].state, AppState::Running);
        assert_eq!(apps[1].state, AppState::Stopped);
        // Starting it again is an error from the supervisor, and
        // the message survives the trip.
        let err = client.start("sleeper").unwrap_err();
        assert!(!err.is_empty(), "re-start should fail with a message");
        // An unknown service is an error too.
        assert!(client.start("ghost").is_err());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        handle.join().unwrap();
    }

    #[test]
    fn unreachable_supervisor_is_a_clean_error() {
        let client = SupervisorClient::new("/tmp/rust-shell-no-such-socket.sock");
        let err = client.status().unwrap_err();
        assert!(err.contains("cannot connect"), "{err}");
        assert!(client.start("x").is_err());
    }

    #[test]
    fn apps_from_manifest_reads_names() {
        let path = format!("/tmp/rust-shell-manifest-{}.toml", std::process::id());
        std::fs::write(
            &path,
            "[[service]]\nname = \"seat-manager\"\nexec = \"/bin/true\"\n\n[[service]]\nname = \"compositor\"\nexec = \"/bin/true\"\n",
        )
        .unwrap();
        let apps = apps_from_manifest(&path).unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].name, "seat-manager");
        assert_eq!(apps[0].state, AppState::Unknown);
        assert!(apps_from_manifest("/tmp/rust-shell-no-such-manifest.toml").is_err());
        let _ = std::fs::remove_file(&path);
    }
}
