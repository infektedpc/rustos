//! Binary control protocol for `initctl` (spec Part 1 item 4).
//!
//! A small, versioned postcard message set over a Unix-domain
//! socket. Every message is framed as a 4-byte little-endian length
//! prefix followed by the postcard payload, so the server can read a
//! whole frame off the stream socket. Frames larger than
//! [`MAX_MESSAGE_BYTES`] are rejected without allocating for them.
//!
//! Protocol version 1. A server that sees a request with another
//! version answers `Err` — it never crashes and never guesses.

use serde::{Deserialize, Serialize};

/// Protocol version. Every request and every reply carries it.
///
/// Version 2: `ServiceStatus` gained `waiting_on` (dependency
/// ordering) — a version-1 client would mis-decode the longer
/// status record, so the version bump makes that a clean error
/// instead of silent garbage.
pub const PROTOCOL_VERSION: u8 = 2;

/// Largest accepted frame (length prefix + payload). A service list
/// is a handful of small records, so 64 KiB is far more than any
/// legitimate message; anything bigger is garbage or hostile.
pub const MAX_MESSAGE_BYTES: usize = 65_536;

/// One command from a client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// Spawn a stopped service by name.
    Start { name: String },
    /// Terminate a running service by name; it stays stopped until
    /// explicitly started again.
    Stop { name: String },
    /// Stop (if running) then start a service by name.
    Restart { name: String },
    /// List every service and its state.
    Status,
}

/// A client request: version + command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMsg {
    pub version: u8,
    pub command: Command,
}

impl RequestMsg {
    /// Build a request stamped with this crate's protocol version.
    pub fn new(command: Command) -> Self {
        RequestMsg {
            version: PROTOCOL_VERSION,
            command,
        }
    }
}

/// Whether a service is running, down, or waiting out its
/// crash-loop delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceState {
    Running,
    Stopped,
    Waiting,
}

impl ServiceState {
    /// Lowercase name for the human-readable `initctl` output.
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceState::Running => "running",
            ServiceState::Stopped => "stopped",
            ServiceState::Waiting => "waiting",
        }
    }
}

/// One service's status, as reported by `Status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub state: ServiceState,
    /// Pid of the running child, if any.
    pub pid: Option<u32>,
    /// Times respawned after the initial start.
    pub restarts: u32,
    /// How the service last exited, if it has exited
    /// ("exit code 1", "killed by signal 15", ...).
    pub last_exit: Option<String>,
    /// Dependencies this service is waiting on before it can
    /// spawn (empty when it is not waiting for anything). Only
    /// meaningful with `state == Waiting` — a service waiting out
    /// its crash-loop delay reports an empty list.
    pub waiting_on: Vec<String>,
}

/// The server's answer to one command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    /// The command did what was asked.
    Ok,
    /// The command failed; `message` says why. Never a crash.
    Err { message: String },
    /// Answer to `Status`.
    Status { services: Vec<ServiceStatus> },
}

/// A server reply: version + response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseMsg {
    pub version: u8,
    pub result: Response,
}

impl ResponseMsg {
    /// Success reply stamped with this crate's protocol version.
    pub fn ok() -> Self {
        ResponseMsg {
            version: PROTOCOL_VERSION,
            result: Response::Ok,
        }
    }

    /// Error reply stamped with this crate's protocol version.
    pub fn err(message: impl Into<String>) -> Self {
        ResponseMsg {
            version: PROTOCOL_VERSION,
            result: Response::Err {
                message: message.into(),
            },
        }
    }

    /// Status reply stamped with this crate's protocol version.
    pub fn status(services: Vec<ServiceStatus>) -> Self {
        ResponseMsg {
            version: PROTOCOL_VERSION,
            result: Response::Status { services },
        }
    }
}

/// Serialize a message into one length-prefixed frame: 4-byte
/// little-endian payload length, then the postcard payload.
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, postcard::Error> {
    let payload = postcard::to_stdvec(msg)?;
    debug_assert!(payload.len() <= MAX_MESSAGE_BYTES);
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Parse a 4-byte length prefix. Errors if the frame claims to be
/// larger than [`MAX_MESSAGE_BYTES`]; the caller must not allocate
/// for it.
pub fn parse_frame_len(header: &[u8; 4]) -> Result<usize, String> {
    let len = u32::from_le_bytes(*header) as usize;
    if len > MAX_MESSAGE_BYTES {
        Err(format!(
            "frame length {len} exceeds maximum {MAX_MESSAGE_BYTES}"
        ))
    } else {
        Ok(len)
    }
}

/// Decode a request from one frame payload.
pub fn decode_request(bytes: &[u8]) -> Result<RequestMsg, postcard::Error> {
    postcard::from_bytes(bytes)
}

/// Decode a response from one frame payload.
pub fn decode_response(bytes: &[u8]) -> Result<ResponseMsg, postcard::Error> {
    postcard::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_status() -> Vec<ServiceStatus> {
        vec![
            ServiceStatus {
                name: "sleeper".to_string(),
                state: ServiceState::Running,
                pid: Some(1234),
                restarts: 2,
                last_exit: Some("exit code 1".to_string()),
                waiting_on: vec![],
            },
            ServiceStatus {
                name: "quiet".to_string(),
                state: ServiceState::Stopped,
                pid: None,
                restarts: 0,
                last_exit: None,
                waiting_on: vec![],
            },
            ServiceStatus {
                name: "compositor".to_string(),
                state: ServiceState::Waiting,
                pid: None,
                restarts: 0,
                last_exit: None,
                waiting_on: vec!["seat-manager".to_string()],
            },
        ]
    }

    #[test]
    fn request_round_trips_through_frame() {
        for command in [
            Command::Start {
                name: "seat-manager".to_string(),
            },
            Command::Stop {
                name: "compositor".to_string(),
            },
            Command::Restart {
                name: "x".to_string(),
            },
            Command::Status,
        ] {
            let req = RequestMsg::new(command);
            let frame = encode_frame(&req).unwrap();
            let len = parse_frame_len(frame[..4].try_into().unwrap()).unwrap();
            assert_eq!(len, frame.len() - 4);
            let back = decode_request(&frame[4..]).unwrap();
            assert_eq!(back, req);
            assert_eq!(back.version, PROTOCOL_VERSION);
        }
    }

    #[test]
    fn response_round_trips_through_frame() {
        for result in [
            Response::Ok,
            Response::Err {
                message: "unknown service 'nope'".to_string(),
            },
            Response::Status {
                services: sample_status(),
            },
        ] {
            let resp = ResponseMsg {
                version: PROTOCOL_VERSION,
                result,
            };
            let frame = encode_frame(&resp).unwrap();
            let back = decode_response(&frame[4..]).unwrap();
            assert_eq!(back, resp);
            assert_eq!(back.version, PROTOCOL_VERSION);
        }
    }

    #[test]
    fn oversize_frame_length_is_rejected() {
        let huge = (MAX_MESSAGE_BYTES + 1) as u32;
        let err = parse_frame_len(&huge.to_le_bytes()).unwrap_err();
        assert!(err.contains("exceeds maximum"));
        // Exactly the maximum is fine.
        let max = MAX_MESSAGE_BYTES as u32;
        assert_eq!(
            parse_frame_len(&max.to_le_bytes()).unwrap(),
            MAX_MESSAGE_BYTES
        );
    }

    #[test]
    fn garbage_payload_does_not_decode() {
        assert!(decode_request(&[0xde, 0xad, 0xbe, 0xef, 0x01, 0x02]).is_err());
        assert!(decode_request(&[]).is_err());
        assert!(decode_response(&[0x00]).is_err());
    }

    #[test]
    fn service_state_names_are_lowercase() {
        assert_eq!(ServiceState::Running.as_str(), "running");
        assert_eq!(ServiceState::Stopped.as_str(), "stopped");
        assert_eq!(ServiceState::Waiting.as_str(), "waiting");
    }
}
