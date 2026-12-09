//! The seat link: the compositor's side of the seat socket.
//!
//! The supervisor hands the compositor its GPU and input fds at
//! spawn time, but the seat keeps owning them: a session switch
//! revokes the input fds the compositor holds (EVIOCREVOKE kills
//! the open file description), so the compositor must re-request
//! its inputs after a switch. That is this module's job — it
//! reuses the supervisor's proven seat client
//! (`rust_init::seat::request_device_fd` / `seat_command`) instead
//! of re-implementing the SEQPACKET/SCM_RIGHTS exchange.
//!
//! How the compositor notices a switch: it polls the seat's
//! `session` command (the active session name) and compares it
//! with the session it last requested fds under. A changed name
//! means the seat moved — re-request. The input fd dying on a
//! read is the other signal (the revoke itself), and it funnels
//! into the same re-request.

use std::os::fd::OwnedFd;

/// The seat socket the compositor re-requests from, and the
/// session it last saw active.
pub struct SeatLink {
    socket_path: String,
    last_session: Option<String>,
}

impl SeatLink {
    /// `socket_path` is the seat daemon's socket
    /// (`/run/seat.sock` by default).
    pub fn new(socket_path: String) -> Self {
        Self {
            socket_path,
            last_session: None,
        }
    }

    /// The socket path this link talks to.
    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    /// The session the compositor last saw active (`None` until
    /// the first successful poll).
    pub fn last_session(&self) -> Option<&str> {
        self.last_session.as_deref()
    }

    /// Ask the seat which session is active right now. Returns
    /// the session name, or the daemon's error (down daemon,
    /// missing socket) as a string.
    pub fn active_session(&self) -> Result<String, String> {
        rust_init::seat::seat_command(&self.socket_path, "session")
    }

    /// Ask the seat for an input fd by name (`input0`, ...).
    pub fn request_input(&self, name: &str) -> Result<OwnedFd, String> {
        rust_init::seat::request_device_fd(&self.socket_path, name)
    }

    /// Poll the seat once and report whether the active session
    /// changed since the last poll. The first successful poll
    /// establishes the baseline and returns `Ok(false)`.
    /// A seat error (daemon down) is `Err` and leaves the
    /// baseline untouched, so the next poll retries.
    pub fn poll_session_changed(&mut self) -> Result<bool, String> {
        let active = self.active_session()?;
        let changed = match &self.last_session {
            None => false,
            Some(last) => *last != active,
        };
        self.last_session = Some(active);
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_link_reports_down_daemon() {
        let link = SeatLink::new("/tmp/does-not-exist-seat.sock".to_string());
        assert!(link.active_session().is_err());
        assert!(link.request_input("input0").is_err());
        assert_eq!(link.last_session(), None);
    }
}
