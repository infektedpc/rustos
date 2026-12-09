//! The mock backend: the full frame loop, no display.
//!
//! This VM has no GPU, no wgpu adapter, and no DRM, so the mock
//! is what the tests and the dev-host smoke test run. It validates
//! the passed GPU fd (proving fd intake) and records every frame
//! it is asked to present, so tests can assert the frame loop
//! ran, in order, with the right frames.

use std::os::fd::OwnedFd;

use rustix::fs::fstat;

use crate::backend::Backend;
use crate::frame::Frame;

/// A headless display of a fixed size.
pub struct MockBackend {
    width: u32,
    height: u32,
    /// Frames presented, in order.
    pub presented: Vec<Frame>,
    /// Whether `init` saw a real GPU fd (fstat succeeded).
    pub gpu_fd_seen: bool,
}

impl MockBackend {
    /// A mock display of `width` x `height` (1024x768 by default).
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            presented: Vec::new(),
            gpu_fd_seen: false,
        }
    }
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new(1024, 768)
    }
}

impl Backend for MockBackend {
    fn init(&mut self, gpu: Option<OwnedFd>) -> Result<(u32, u32), String> {
        // The one thing the mock proves about the GPU fd: it is a
        // real, open fd. A closed or bogus number fails fstat and
        // the compositor refuses to start — same intake check the
        // real backend performs before it modesets.
        if let Some(fd) = gpu {
            fstat(&fd).map_err(|e| format!("gpu fd is not a valid fd: {e}"))?;
            self.gpu_fd_seen = true;
        }
        Ok((self.width, self.height))
    }

    fn present(&mut self, frame: &Frame) -> Result<(), String> {
        self.presented.push(frame.clone());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "mock"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_records_frames_in_order() {
        let mut b = MockBackend::new(64, 48);
        assert_eq!(b.init(None).unwrap(), (64, 48));
        assert!(!b.gpu_fd_seen);
        let f1 = crate::frame::first_frame(64, 48);
        let f2 = crate::frame::first_frame(64, 48);
        b.present(&f1).unwrap();
        b.present(&f2).unwrap();
        assert_eq!(b.presented.len(), 2);
        assert_eq!(b.presented[0], f1);
        assert_eq!(b.presented[1], f2);
    }

    // No bogus-fd test here, deliberately: an `OwnedFd` is valid
    // by construction, and fabricating one for a closed fd number
    // aborts the test process on drop (IO-safety violation in
    // debug builds). The intake validation for a closed number
    // lives where the number becomes an fd — `take_passed_fd`
    // (tested in `compositor`) and the `fd_intake` integration
    // test (closed fd 3 → clean exit 1).
}
