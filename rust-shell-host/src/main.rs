//! rust-shell-host binary.
//!
//! Modes:
//! - `serve` (default): live runtime socket + seat-input socket
//!   + ticker, presenting to mock/DRM scanout per config.
//! - `legacy-once`: spawn today's scripted tok-ui runtime once
//!   with translated `--event` specs, present its final frame.
//!   Proof/demo path until the runtime grows the live socket.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::ExitCode;

use rust_shell_host::config::HostConfig;
use rust_shell_host::host::{run_legacy_and_present, start_host};
use rust_shell_host::protocol::SeatEvent;
use rust_shell_host::scanout::{DrmScanout, MockScanout, Scanout};

fn usage() -> ExitCode {
    eprintln!(
        "usage: rust-shell-host --config PATH [serve]\n\
         \x20      rust-shell-host --config PATH legacy-once [--event JSON]..."
    );
    ExitCode::from(2)
}

fn make_scanout(config: &HostConfig) -> Result<Box<dyn Scanout>, String> {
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

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut mode = "serve".to_string();
    let mut events: Vec<SeatEvent> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => match args.next() {
                Some(path) => config_path = Some(PathBuf::from(path)),
                None => return usage(),
            },
            "serve" | "legacy-once" => mode = arg,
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
