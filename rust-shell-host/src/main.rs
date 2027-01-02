//! rust-shell-host binary.
//!
//! Modes:
//! - `serve` (default): live runtime socket + seat-input socket
//!   + ticker, presenting to mock/DRM scanout per config.
//!     With `spawn_runtime` + evdev input fds this is the
//!     desktop boot shape: host owns GPU/input, spawns runtime.
//! - `legacy-once`: spawn today's scripted tok-ui runtime once
//!   with translated `--event` specs, present its final frame.
//! - `provision`: per-boot token generation (one-shot init
//!   service): writes hash-only rust-services config + host
//!   token file under /run. No token is ever baked into an
//!   image or printed.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::ExitCode;

use rust_shell_host::config::HostConfig;
use rust_shell_host::host::{run_legacy_and_present, start_host};
use rust_shell_host::protocol::SeatEvent;
use rust_shell_host::scanout::{DrmScanout, MockScanout, Scanout};

/// Print the host command line to stderr and return exit code 2.
/// The desktop UI is presented by the host's scanout, not this text.
fn usage() -> ExitCode {
    eprintln!(
        "usage: rust-shell-host --config PATH [serve]\n\
         \x20      rust-shell-host --config PATH legacy-once [--event JSON]...\n\
         \x20      rust-shell-host provision [--services-config PATH] [--token-file PATH]"
    );
    ExitCode::from(2)
}

/// Build the configured scanout, degrading a failed DRM scanout to
/// mock (frames to a PPM) so the desktop UI session still runs
/// headless.
fn make_scanout(config: &HostConfig) -> Result<Box<dyn Scanout>, String> {
    match make_scanout_inner(config) {
        Ok(scanout) => Ok(scanout),
        Err(e) if config.scanout == "drm" => {
            // No usable DRM device (missing module, placeholder fd
            // from init, ...): degrade to mock scanout instead of
            // dying and stalling everything waiting on the host.
            let ppm = config
                .ppm_out
                .clone()
                .unwrap_or_else(|| std::path::PathBuf::from("/tmp/presented.ppm"));
            eprintln!(
                "[shell-host] warning: DRM scanout unavailable ({e}); falling back to mock scanout, frames -> {}",
                ppm.display()
            );
            Ok(Box::new(MockScanout::new(Some(ppm))))
        }
        Err(e) => Err(e),
    }
}

/// Build exactly the configured scanout (mock or DRM from fd/card)
/// with no fallback; `make_scanout` owns the degrade policy.
fn make_scanout_inner(config: &HostConfig) -> Result<Box<dyn Scanout>, String> {
    match config.scanout.as_str() {
        "mock" => Ok(Box::new(MockScanout::new(config.ppm_out.clone()))),
        "drm" => {
            let scanout = if let Some(fd) = config.gpu_fd {
                // SAFETY: config names an fd handed down by
                // rust-init SeatAccess(gpu); taking ownership is
                // the documented contract (compositor does same).
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                DrmScanout::from_fd(owned)?
            } else if let Some(card) = &config.drm_card {
                DrmScanout::from_card_path(card)?
            } else {
                return Err("scanout=drm needs gpu_fd or drm_card in config".to_string());
            };
            let (width, height) = scanout.mode_size();
            println!("[shell-host] DRM mode {width}x{height}");
            Ok(Box::new(scanout))
        }
        other => Err(format!("unknown scanout {other:?}")),
    }
}

use std::os::fd::FromRawFd;

/// Dispatch serve/legacy-once/provision: host the desktop UI runtime,
/// present its frames to scanout, and translate seat input for it.
fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut mode = "serve".to_string();
    let mut events: Vec<SeatEvent> = Vec::new();
    let mut provision_paths = rust_shell_host::provision::ProvisionPaths::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => match args.next() {
                Some(path) => config_path = Some(PathBuf::from(path)),
                None => return usage(),
            },
            "--services-config" => match args.next() {
                Some(path) => provision_paths.services_config = PathBuf::from(path),
                None => return usage(),
            },
            "--token-file" => match args.next() {
                Some(path) => provision_paths.token_file = PathBuf::from(path),
                None => return usage(),
            },
            "serve" | "legacy-once" | "provision" => mode = arg,
            "--event" => match args.next() {
                Some(text) => match serde_json::from_str::<SeatEvent>(&text) {
                    Ok(event) => events.push(event),
                    Err(e) => {
                        eprintln!("[shell-host] bad --event JSON {text:?}: {e}");
                        return ExitCode::from(2);
                    }
                },
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    if mode == "provision" {
        return match rust_shell_host::provision::provision(&provision_paths) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("[shell-host] provision failed: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let Some(config_path) = config_path else {
        return usage();
    };
    let config = match HostConfig::load(&config_path) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("[shell-host] {e}");
            return ExitCode::from(2);
        }
    };

    match mode.as_str() {
        "legacy-once" => {
            let scanout = match make_scanout(&config) {
                Ok(scanout) => scanout,
                Err(e) => {
                    eprintln!("[shell-host] {e}");
                    return ExitCode::FAILURE;
                }
            };
            match run_legacy_and_present(&config, &events, scanout) {
                Ok((outcome, core)) => {
                    println!(
                        "[shell-host] legacy frame {} presented via {} ({} frames)",
                        outcome.frame.seq,
                        core.scanout_name(),
                        core.frames_presented
                    );
                    print!("{}", outcome.stdout);
                    if !outcome.stderr.is_empty() {
                        eprint!("{}", outcome.stderr);
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("[shell-host] legacy-once failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            let scanout = match make_scanout(&config) {
                Ok(scanout) => scanout,
                Err(e) => {
                    eprintln!("[shell-host] {e}");
                    return ExitCode::FAILURE;
                }
            };
            match start_host(&config, scanout) {
                Ok(handle) => {
                    println!(
                        "[shell-host] serving: runtime={} input={}",
                        handle.runtime_socket.display(),
                        handle.input_socket.display()
                    );
                    // Daemon lifetime: park until killed by init.
                    loop {
                        std::thread::park();
                    }
                }
                Err(e) => {
                    eprintln!("[shell-host] {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

// local tree in a scratch copy 2026-12-21 (see PLAN.md).

#[cfg(test)]
mod tests {
    use super::*;
    use rust_shell_host::frame::FrameBuffer;

    fn unique_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rust-shell-host-degrade-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn drm_config(ppm: PathBuf) -> HostConfig {
        HostConfig {
            scanout: "drm".to_string(),
            ppm_out: Some(ppm),
            ..HostConfig::default()
        }
    }

    fn present_one_frame(scanout: &mut Box<dyn Scanout>) {
        // 16x16 is FrameBuffer's minimum supported size.
        let frame = FrameBuffer::new(16, 16, 1, "default", 0, 0, vec![0u8; 16 * 16 * 4]).unwrap();
        scanout.present(&frame).expect("mock scanout presents");
    }

    fn assert_mock_ppm_written(ppm: &std::path::Path) {
        let bytes = std::fs::read(ppm).expect("fallback mock scanout wrote the PPM");
        assert!(
            bytes.starts_with(b"P6\n16 16\n255\n"),
            "PPM header: {bytes:?}"
        );
        let _ = std::fs::remove_file(ppm);
    }

    /// Bogus card path: DRM open fails, host degrades to mock
    /// instead of dying and stalling everything waiting on it.
    #[test]
    fn drm_with_bogus_card_falls_back_to_mock_scanout() {
        let ppm = unique_path("presented.ppm");
        let mut config = drm_config(ppm.clone());
        config.drm_card = Some(PathBuf::from("/nonexistent/rust-shell-host-test-card"));
        let mut scanout = make_scanout(&config).expect("drm failure degrades to mock");
        assert_eq!(scanout.name(), "mock");
        present_one_frame(&mut scanout);
        assert_mock_ppm_written(&ppm);
    }

    /// The exact init-placeholder path: rust-init could not get
    /// the seat GPU and passed /dev/null at the gpu fd. DrmScanout
    /// must reject it and the wrapper must degrade to mock.
    #[test]
    fn drm_with_dev_null_placeholder_fd_falls_back_to_mock_scanout() {
        let ppm = unique_path("presented.ppm");
        let null = std::fs::File::open("/dev/null").unwrap();
        let mut config = drm_config(ppm.clone());
        config.gpu_fd = Some(std::os::fd::AsRawFd::as_raw_fd(&null));
        // make_scanout_inner takes ownership of gpu_fd
        // (OwnedFd::from_raw_fd, the documented init contract), so
        // the File must not also close it.
        std::mem::forget(null);
        let mut scanout = make_scanout(&config).expect("placeholder fd degrades to mock");
        assert_eq!(scanout.name(), "mock");
        present_one_frame(&mut scanout);
        assert_mock_ppm_written(&ppm);
    }

    /// Pins current wrapper behaviour, flagged in PLAN.md as a
    /// decision to confirm: scanout=drm with neither gpu_fd nor
    /// drm_card is a config error, but the wrapper degrades it to
    /// mock like any other DRM failure. If config
    /// errors are to hard-fail, this test flips to expect_err and the
    /// wrapper learns to distinguish.
    #[test]
    fn drm_without_card_or_fd_also_falls_back_to_mock_scanout() {
        let ppm = unique_path("presented.ppm");
        let config = drm_config(ppm.clone());
        let mut scanout = make_scanout(&config).expect("drm config gap degrades to mock");
        assert_eq!(scanout.name(), "mock");
        present_one_frame(&mut scanout);
        assert_mock_ppm_written(&ppm);
    }

    /// Only "drm" degrades. An unknown scanout name is a config
    /// error and still propagates — no silent mock.
    #[test]
    fn unknown_scanout_still_errors() {
        let ppm = unique_path("presented.ppm");
        let config = HostConfig {
            scanout: "vulkan".to_string(),
            ppm_out: Some(ppm.clone()),
            ..HostConfig::default()
        };
        let err = make_scanout(&config)
            .err()
            .expect("unknown scanout must error");
        assert!(err.contains("unknown scanout"), "{err}");
        assert!(!ppm.exists(), "no fallback PPM on a config error");
    }

    #[test]
    fn explicit_mock_scanout_still_works() {
        let ppm = unique_path("presented.ppm");
        let config = HostConfig {
            scanout: "mock".to_string(),
            ppm_out: Some(ppm.clone()),
            ..HostConfig::default()
        };
        let mut scanout = make_scanout(&config).unwrap();
        assert_eq!(scanout.name(), "mock");
        present_one_frame(&mut scanout);
        assert_mock_ppm_written(&ppm);
    }
}
