//! Host core + socket servers + legacy runtime adapter.
//!
//! Verified runtime seam (tok-ui runtime, 2026-12-16): today's
//! runtime is one-shot and scripted — `--event` specs in,
//! `PREFIX.frameN.ppm` + `PREFIX.frameN.scene.json` out, cursor
//! *name* in scene JSON, no cursor position, no live socket.
//! So this host has two intake paths:
//!
//! 1. Live protocol (protocol.rs): the seam the runtime grows
//!    into; proven here against a fake runtime speaking it.
//! 2. Legacy adapter: spawn today's runtime with translated
//!    `--event` specs, token on fd 3, read the last frame PPM +
//!    scene JSON, present it. One-shot proof/demo path, NOT a
//!    live session (replaying events would repeat side effects,
//!    so the host never does that).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::HostConfig;
use crate::evdev::{decode_event, EvdevTranslator, EVENT_BYTES};
use crate::frame::FrameBuffer;
use crate::protocol::{
    read_message, write_message, SeatEvent, MAX_INPUT_LINE_BYTES, PROTOCOL_VERSION,
};
use crate::scanout::Scanout;

pub const MAX_QUEUED_MESSAGES: usize = 1024;

/// Shared host state. One mutex: frame present, input forward,
/// and ticks are all short; no async runtime in this tree.
pub struct HostCore {
    scanout: Box<dyn Scanout>,
    runtime_writer: Option<Arc<Mutex<UnixStream>>>,
    queue: VecDeque<SeatEvent>,
    focused: Option<String>,
    cursor_x: i32,
    cursor_y: i32,
    pub frames_presented: u64,
    pub last_seq: Option<u64>,
    pub dropped_messages: u64,
}

impl HostCore {
    pub fn new(scanout: Box<dyn Scanout>) -> Self {
        Self {
            scanout,
            runtime_writer: None,
            queue: VecDeque::new(),
            focused: None,
            cursor_x: 0,
            cursor_y: 0,
            frames_presented: 0,
            last_seq: None,
            dropped_messages: 0,
        }
    }

    pub fn scanout_name(&self) -> &'static str {
        self.scanout.name()
    }

    pub fn focused(&self) -> Option<&str> {
        self.focused.as_deref()
    }

    pub fn cursor_pos(&self) -> (i32, i32) {
        (self.cursor_x, self.cursor_y)
    }

    /// Composite cursor and present one frame.
    pub fn present_frame(&mut self, mut frame: FrameBuffer) -> Result<(), String> {
        // Runtime frames may omit cursor position (today's scene
        // JSON has only the name): fall back to last pointer pos.
        if frame.cursor_x == 0 && frame.cursor_y == 0 {
            frame.cursor_x = self.cursor_x;
            frame.cursor_y = self.cursor_y;
        } else {
            self.cursor_x = frame.cursor_x;
            self.cursor_y = frame.cursor_y;
        }
        let seq = frame.seq;
        frame.composite_cursor();
        self.scanout.present(&frame)?;
        self.frames_presented += 1;
        self.last_seq = Some(seq);
        Ok(())
    }

    pub fn set_focused(&mut self, focused: Option<String>) {
        if focused.is_some() {
            self.focused = focused;
        }
    }

    /// Translate and forward one seat event. Returns the exact
    /// runtime message (sent now, or queued until a runtime
    /// connects; queue is bounded, oldest dropped + counted).
    pub fn forward_seat_event(&mut self, event: &SeatEvent) -> Result<Value, String> {
        event.validate()?;
        if let SeatEvent::Pointer { x, y, .. } = event {
            self.cursor_x = *x;
            self.cursor_y = *y;
        }
        let message = event.runtime_message(self.focused.as_deref());
        self.send_or_queue(event.clone());
        Ok(message)
    }

    pub fn tick(&mut self, advance_ms: u64) -> Value {
        let event = SeatEvent::Tick { advance_ms };
        let message = event.runtime_message(None);
        self.send_or_queue(event);
        message
    }

    fn send_or_queue(&mut self, event: SeatEvent) {
        if let Some(writer) = &self.runtime_writer {
            // Translate at send time: focused-component routing
            // uses the latest hello/frame, not enqueue-time state.
            let message = event.runtime_message(self.focused.as_deref());
            let sent = writer
                .lock()
                .map(|mut stream| write_message(&mut *stream, &message, &[]).is_ok())
                .unwrap_or(false);
            if sent {
                return;
            }
            // Dead runtime: detach and queue for the next one.
            self.runtime_writer = None;
        }
        if self.queue.len() >= MAX_QUEUED_MESSAGES {
            self.queue.pop_front();
            self.dropped_messages += 1;
        }
        self.queue.push_back(event);
    }

    /// Attach a live runtime writer and flush queued input/ticks.
    pub fn attach_runtime(&mut self, writer: Arc<Mutex<UnixStream>>) {
        self.runtime_writer = Some(writer);
        while let Some(event) = self.queue.pop_front() {
            let message = event.runtime_message(self.focused.as_deref());
            let sent = self
                .runtime_writer
                .as_ref()
                .and_then(|w| w.lock().ok())
                .map(|mut stream| write_message(&mut *stream, &message, &[]).is_ok())
                .unwrap_or(false);
            if !sent {
                self.queue.push_front(event);
                self.runtime_writer = None;
                break;
            }
        }
    }

    pub fn detach_runtime(&mut self) {
        self.runtime_writer = None;
    }

    pub fn queued(&self) -> usize {
        self.queue.len()
    }
}

pub type SharedCore = Arc<Mutex<HostCore>>;

fn bind_socket(path: &Path) -> Result<UnixListener, String> {
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(format!(
                    "{} is already served by a running host",
                    path.display()
                ))
            }
            Err(_) => {
                std::fs::remove_file(path)
                    .map_err(|e| format!("cannot remove stale socket {}: {e}", path.display()))?;
            }
        }
    }
    UnixListener::bind(path).map_err(|e| format!("cannot bind {}: {e}", path.display()))
}

/// Running host: listeners + ticker thread. Dropping the handle
/// does not stop threads (daemon lifetime); tests just exit.
pub struct HostHandle {
    pub core: SharedCore,
    pub runtime_socket: PathBuf,
    pub input_socket: PathBuf,
    stop: Arc<AtomicBool>,
}

impl HostHandle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Start the live host: runtime socket, input socket, ticker.
/// Input events arriving before a runtime connects are queued.
pub fn start_host(config: &HostConfig, scanout: Box<dyn Scanout>) -> Result<HostHandle, String> {
    config.validate()?;
    if config.spawn_runtime {
        config.validate_spawn()?;
    }
    // The scanout's hardware mode wins over config viewport:
    // the runtime must render exactly the mode size.
    let (width, height) = scanout.mode_size().unwrap_or((config.width, config.height));
    let runtime_listener = bind_socket(&config.runtime_socket)?;
    let input_listener = bind_socket(&config.input_socket)?;
    let core: SharedCore = Arc::new(Mutex::new(HostCore::new(scanout)));
    let stop = Arc::new(AtomicBool::new(false));

    // Runtime connections: hello, then frames.
    {
        let core = Arc::clone(&core);
        thread::spawn(move || {
            for stream in runtime_listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let core = Arc::clone(&core);
                        thread::spawn(move || serve_runtime_connection(stream, &core));
                    }
                    Err(e) => eprintln!("[shell-host] runtime accept failed: {e}"),
                }
            }
        });
    }
    // Seat input connections: NDJSON events.
    {
        let core = Arc::clone(&core);
        thread::spawn(move || {
            for stream in input_listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let core = Arc::clone(&core);
                        thread::spawn(move || serve_input_connection(stream, &core));
                    }
                    Err(e) => eprintln!("[shell-host] input accept failed: {e}"),
                }
            }
        });
    }
    spawn_ticker(Arc::clone(&core), config.tick_ms, Arc::clone(&stop));

    // Real seat input: evdev fds from rust-init SeatAccess
    // and/or device paths (bring-up). One shared translator so
    // shift/pointer state is coherent across nodes.
    if !config.input_fds.is_empty() || !config.input_paths.is_empty() {
        let translator = Arc::new(Mutex::new(EvdevTranslator::new(width, height)));
        for fd in &config.input_fds {
            // SAFETY: config names fds handed down by rust-init
            // SeatAccess(inputN); taking ownership is the
            // documented contract (same as gpu_fd).
            let owned = unsafe { OwnedFd::from_raw_fd(*fd) };
            spawn_evdev_reader(
                std::fs::File::from(owned),
                Arc::clone(&translator),
                Arc::clone(&core),
                format!("fd {fd}"),
            );
        }
        for path in &config.input_paths {
            match std::fs::File::open(path) {
                Ok(file) => spawn_evdev_reader(
                    file,
                    Arc::clone(&translator),
                    Arc::clone(&core),
                    path.display().to_string(),
                ),
                Err(e) => eprintln!("[shell-host] cannot open input {}: {e}", path.display()),
            }
        }
    }

    if config.spawn_runtime {
        spawn_runtime_supervisor(config.clone(), width, height, Arc::clone(&stop));
    }

    println!(
        "[shell-host] up: runtime={} input={} tick={}ms viewport={}x{}",
        config.runtime_socket.display(),
        config.input_socket.display(),
        config.tick_ms,
        width,
        height
    );
    Ok(HostHandle {
        core,
        runtime_socket: config.runtime_socket.clone(),
        input_socket: config.input_socket.clone(),
        stop,
    })
}

/// Timer thread: tick events so the taskbar clock advances even
/// with no input. Ticks queue like input when no runtime is up.
pub fn spawn_ticker(
    core: SharedCore,
    tick_ms: u64,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(tick_ms));
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(mut core) = core.lock() {
                core.tick(tick_ms);
            }
        }
    })
}

fn serve_runtime_connection(stream: UnixStream, core: &SharedCore) {
    let Ok(mut read_half) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(Mutex::new(stream));
    // Hello first.
    let hello = match read_message(&mut read_half) {
        Ok(Some((header, _))) => header,
        _ => return,
    };
    if hello.get("type").and_then(Value::as_str) != Some("hello")
        || hello.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION)
    {
        eprintln!("[shell-host] runtime hello rejected: {hello}");
        return;
    }
    let width = hello.get("width").and_then(Value::as_u64).unwrap_or(0);
    let height = hello.get("height").and_then(Value::as_u64).unwrap_or(0);
    println!("[shell-host] runtime hello {width}x{height}");
    if let Ok(mut core) = core.lock() {
        core.set_focused(
            hello
                .get("focused")
                .and_then(Value::as_str)
                .map(str::to_string),
        );
        core.attach_runtime(Arc::clone(&writer));
    }
    loop {
        let (header, payload) = match read_message(&mut read_half) {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(e) => {
                eprintln!("[shell-host] runtime protocol error: {e}");
                break;
            }
        };
        if header.get("type").and_then(Value::as_str) != Some("frame") {
            eprintln!("[shell-host] ignoring non-frame runtime message: {header}");
            continue;
        }
        let frame = FrameBuffer::new(
            header.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            header.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            header.get("seq").and_then(Value::as_u64).unwrap_or(0),
            header
                .get("cursor_name")
                .and_then(Value::as_str)
                .unwrap_or("default"),
            header.get("cursor_x").and_then(Value::as_i64).unwrap_or(0) as i32,
            header.get("cursor_y").and_then(Value::as_i64).unwrap_or(0) as i32,
            payload,
        );
        match frame {
            Ok(frame) => {
                let seq = frame.seq;
                if let Ok(mut core) = core.lock() {
                    core.set_focused(
                        header
                            .get("focused")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    );
                    match core.present_frame(frame) {
                        Ok(()) => println!("[shell-host] frame {seq} presented"),
                        Err(e) => eprintln!("[shell-host] present failed: {e}"),
                    }
                }
            }
            Err(e) => eprintln!("[shell-host] bad frame rejected: {e}"),
        }
    }
    if let Ok(mut core) = core.lock() {
        core.detach_runtime();
    }
    println!("[shell-host] runtime disconnected");
}

fn serve_input_connection(stream: UnixStream, core: &SharedCore) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        match reader
            .by_ref()
            .take(MAX_INPUT_LINE_BYTES as u64 + 1)
            .read_line(&mut line)
        {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if line.len() > MAX_INPUT_LINE_BYTES {
            eprintln!("[shell-host] oversize input line dropped");
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let event: SeatEvent = match serde_json::from_str(line.trim()) {
            Ok(event) => event,
            Err(e) => {
                eprintln!("[shell-host] bad seat event {line:?}: {e}");
                continue;
            }
        };
        if let Ok(mut core) = core.lock() {
            if let Err(e) = core.forward_seat_event(&event) {
                eprintln!("[shell-host] seat event rejected: {e}");
            }
        }
    }
}

// ---------------------------------------------------------------------
// Legacy one-shot adapter for today's scripted runtime.
// ---------------------------------------------------------------------

pub struct LegacyOutcome {
    pub frame: FrameBuffer,
    pub frame_path: PathBuf,
    pub scene_path: PathBuf,
    pub stdout: String,
    pub stderr: String,
}

/// Build the runtime argv. The token is NOT here (fd 3), roots
/// beyond the first are NOT here (runtime takes one `--root`).
pub fn legacy_runtime_args(
    config: &HostConfig,
    event_specs: &[String],
) -> Result<Vec<String>, String> {
    config.validate_legacy()?;
    let mut args = vec![
        "--socket".to_string(),
        config.services_socket.to_string_lossy().into_owned(),
        "--token-fd".to_string(),
        "3".to_string(),
        "--shell".to_string(),
        config
            .shell_dir
            .as_ref()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        "--root".to_string(),
        config.roots[0].to_string_lossy().into_owned(),
        "--out".to_string(),
        config.frame_prefix.to_string_lossy().into_owned(),
        "--w".to_string(),
        config.width.to_string(),
        "--h".to_string(),
        config.height.to_string(),
    ];
    if let Some(prelude) = &config.prelude {
        args.push("--prelude".to_string());
        args.push(prelude.to_string_lossy().into_owned());
    }
    if let Some(tokui) = &config.tokui_bin {
        args.push("--tokui".to_string());
        args.push(tokui.to_string_lossy().into_owned());
    }
    if let Some(clock) = &config.clock {
        args.push("--clock".to_string());
        args.push(clock.clone());
    }
    for spec in event_specs {
        args.push("--event".to_string());
        args.push(spec.clone());
    }
    Ok(args)
}

fn set_cloexec(fd: &OwnedFd) -> Result<(), String> {
    let flags = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFD)
        .map_err(|e| format!("fcntl F_GETFD: {e}"))?;
    nix::fcntl::fcntl(
        fd,
        nix::fcntl::FcntlArg::F_SETFD(
            nix::fcntl::FdFlag::from_bits_truncate(flags) | nix::fcntl::FdFlag::FD_CLOEXEC,
        ),
    )
    .map_err(|e| format!("fcntl F_SETFD: {e}"))?;
    Ok(())
}

/// Run today's runtime once with translated seat events, then
/// load and return its final frame. Cursor name/focused come
/// from the scene JSON; cursor position is the last pointer
/// event (scene JSON carries no position — tok-ui note).
pub fn run_legacy_once(
    config: &HostConfig,
    events: &[SeatEvent],
    focused: Option<&str>,
) -> Result<LegacyOutcome, String> {
    let mut specs = Vec::new();
    let mut cursor = (0i32, 0i32);
    for event in events {
        event.validate()?;
        if let SeatEvent::Pointer { x, y, .. } = event {
            cursor = (*x, *y);
        }
        specs.push(event.legacy_event_spec(focused)?);
    }
    let args = legacy_runtime_args(config, &specs)?;
    let token = config.resolve_token()?;
    let runtime_bin = config.runtime_bin.as_ref().unwrap();

    // Token pipe: child end dup2'd to fd 3 in pre_exec. Token is
    // never on argv and never in the child's environment.
    let (mut token_writer, token_reader) =
        UnixStream::pair().map_err(|e| format!("cannot create token pipe: {e}"))?;
    let reader_fd = OwnedFd::from(token_reader);
    set_cloexec(&reader_fd)?;
    let reader_raw = reader_fd.as_raw_fd();

    let mut command = Command::new(runtime_bin);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: pre_exec runs after fork, before exec; it only
    // dup2's the token pipe read end onto fd 3 (dup2 clears
    // CLOEXEC on the target) and returns an error on failure.
    unsafe {
        command.pre_exec(move || {
            if nix::libc::dup2(reader_raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|e| format!("cannot spawn runtime {}: {e}", runtime_bin.display()))?;
    drop(reader_fd);
    token_writer
        .write_all(token.as_bytes())
        .and_then(|()| token_writer.write_all(b"\n"))
        .map_err(|e| format!("cannot write token to runtime fd: {e}"))?;
    drop(token_writer);
    let output = child
        .wait_with_output()
        .map_err(|e| format!("runtime wait failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(format!(
            "runtime exited {}: stdout={stdout:?} stderr={stderr:?}",
            output.status
        ));
    }

    // Final frame = highest PREFIX.frameN.ppm.
    let (seq, frame_path) = latest_frame_file(&config.frame_prefix)?;
    let scene_path = frame_path.with_extension("scene.json");
    let mut cursor_name = "default".to_string();
    if let Ok(scene_text) = std::fs::read_to_string(&scene_path) {
        if let Ok(scene) = serde_json::from_str::<Value>(&scene_text) {
            if let Some(name) = scene.get("cursor").and_then(Value::as_str) {
                cursor_name = name.to_string();
            }
        }
    }
    let ppm = std::fs::read(&frame_path)
        .map_err(|e| format!("cannot read frame {}: {e}", frame_path.display()))?;
    let frame = FrameBuffer::from_ppm(&ppm, seq, cursor_name, cursor.0, cursor.1)?;
    println!(
        "[shell-host] legacy frame {seq} from {} ({}x{}, cursor {})",
        frame_path.display(),
        frame.width,
        frame.height,
        frame.cursor_name
    );
    Ok(LegacyOutcome {
        frame,
        frame_path,
        scene_path,
        stdout,
        stderr,
    })
}

fn latest_frame_file(prefix: &Path) -> Result<(u64, PathBuf), String> {
    let parent = prefix.parent().unwrap_or_else(|| Path::new("."));
    let stem = prefix
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut best: Option<(u64, PathBuf)> = None;
    let entries = std::fs::read_dir(parent)
        .map_err(|e| format!("cannot list frame dir {}: {e}", parent.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(&format!("{stem}.frame")) else {
            continue;
        };
        let Some(seq_text) = rest.strip_suffix(".ppm") else {
            continue;
        };
        if let Ok(seq) = seq_text.parse::<u64>() {
            if best
                .as_ref()
                .map(|(best_seq, _)| seq > *best_seq)
                .unwrap_or(true)
            {
                best = Some((seq, entry.path()));
            }
        }
    }
    best.ok_or_else(|| format!("runtime wrote no {}.frameN.ppm", prefix.display()))
}

/// Convenience for tests/manual proof: legacy run + present.
pub fn run_legacy_and_present(
    config: &HostConfig,
    events: &[SeatEvent],
    scanout: Box<dyn Scanout>,
) -> Result<(LegacyOutcome, HostCore), String> {
    let outcome = run_legacy_once(config, events, None)?;
    let mut core = HostCore::new(scanout);
    core.present_frame(outcome.frame.clone())?;
    Ok((outcome, core))
}

/// Read one evdev node forever, translating records into seat
/// events on the shared core. EOF/error ends the thread with a
/// log line (a revoked input on session switch lands here;
/// re-requesting fds from the seat daemon is a later seam).
fn spawn_evdev_reader(
    mut file: std::fs::File,
    translator: Arc<Mutex<EvdevTranslator>>,
    core: SharedCore,
    label: String,
) {
    thread::spawn(move || {
        println!("[shell-host] evdev input reading {label}");
        let mut pending: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match file.read(&mut buf) {
                Ok(0) => {
                    eprintln!("[shell-host] evdev input {label} EOF, reader stopping");
                    return;
                }
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    while pending.len() >= EVENT_BYTES {
                        let Some(ev) = decode_event(&pending[..EVENT_BYTES]) else {
                            break;
                        };
                        pending.drain(..EVENT_BYTES);
                        let events = match translator.lock() {
                            Ok(mut tr) => tr.translate(ev),
                            Err(_) => return,
                        };
                        if let Ok(mut core) = core.lock() {
                            for event in &events {
                                if let Err(e) = core.forward_seat_event(event) {
                                    eprintln!("[shell-host] seat event rejected: {e}");
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[shell-host] evdev input {label} read failed: {e}");
                    return;
                }
            }
        }
    });
}

/// Build the live-runtime argv. Tokens are NOT here (fds 3/4).
/// All granted roots are passed (live runtime repeats --root).
pub fn live_runtime_args(config: &HostConfig, width: u32, height: u32) -> Vec<String> {
    let mut args = vec![
        "--socket".to_string(),
        config.services_socket.to_string_lossy().into_owned(),
        "--token-fd".to_string(),
        "3".to_string(),
        "--human-token-fd".to_string(),
        "4".to_string(),
        "--shell".to_string(),
        config
            .shell_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        "--live-socket".to_string(),
        config.runtime_socket.to_string_lossy().into_owned(),
        "--w".to_string(),
        width.to_string(),
        "--h".to_string(),
        height.to_string(),
    ];
    for root in &config.roots {
        args.push("--root".to_string());
        args.push(root.to_string_lossy().into_owned());
    }
    if let Some(prelude) = &config.prelude {
        args.push("--prelude".to_string());
        args.push(prelude.to_string_lossy().into_owned());
    }
    if let Some(agent_socket) = &config.agent_socket {
        args.push("--agent-socket".to_string());
        args.push(agent_socket.to_string_lossy().into_owned());
    }
    args
}

/// Spawn the runtime once. Session token on fd 3, approver
/// (human) token on fd 4 — same per-boot human token today:
/// the shell session runs as the human principal, which is
/// what Settings->Agents authority assumes until A3 manifests.
fn spawn_runtime_once(
    config: &HostConfig,
    width: u32,
    height: u32,
) -> Result<std::process::Child, String> {
    let token = config.resolve_token()?;
    let runtime_bin = config
        .runtime_bin
        .as_ref()
        .ok_or("spawn_runtime needs runtime_bin")?;
    let args = live_runtime_args(config, width, height);
    let (mut session_writer, session_reader) =
        UnixStream::pair().map_err(|e| format!("cannot create token pipe: {e}"))?;
    let (mut human_writer, human_reader) =
        UnixStream::pair().map_err(|e| format!("cannot create token pipe: {e}"))?;
    let session_fd = OwnedFd::from(session_reader);
    let human_fd = OwnedFd::from(human_reader);
    set_cloexec(&session_fd)?;
    set_cloexec(&human_fd)?;
    let session_raw = session_fd.as_raw_fd();
    let human_raw = human_fd.as_raw_fd();
    let mut command = Command::new(runtime_bin);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // SAFETY: pre_exec after fork, before exec; dup2 token
    // pipes onto fds 3/4 (dup2 clears CLOEXEC on targets).
    unsafe {
        command.pre_exec(move || {
            if nix::libc::dup2(session_raw, 3) < 0 || nix::libc::dup2(human_raw, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|e| format!("cannot spawn runtime {}: {e}", runtime_bin.display()))?;
    drop(session_fd);
    drop(human_fd);
    for writer in [&mut session_writer, &mut human_writer] {
        writer
            .write_all(token.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(|e| format!("cannot write token to runtime fd: {e}"))?;
    }
    drop(session_writer);
    drop(human_writer);
    println!(
        "[shell-host] runtime spawned pid {} at {}x{}",
        child.id(),
        width,
        height
    );
    Ok(child)
}

/// Keep the runtime alive: respawn on exit with a short delay.
/// A desktop that dies to a black screen with no log is the
/// failure mode this exists to prevent.
fn spawn_runtime_supervisor(config: HostConfig, width: u32, height: u32, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match spawn_runtime_once(&config, width, height) {
                Ok(mut child) => match child.wait() {
                    Ok(status) => {
                        eprintln!("[shell-host] runtime exited {status}; respawning in 1s");
                    }
                    Err(e) => eprintln!("[shell-host] runtime wait failed: {e}"),
                },
                Err(e) => eprintln!("[shell-host] {e}; retrying in 1s"),
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

pub fn hello_message(width: u32, height: u32, focused: Option<&str>) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "hello",
        "width": width,
        "height": height,
        "focused": focused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanout::MockScanout;

    #[test]
    fn queue_then_flush_and_tick() {
        let mut core = HostCore::new(Box::new(MockScanout::new(None)));
        let message = core
            .forward_seat_event(&SeatEvent::Pointer {
                kind: "down".to_string(),
                x: 5,
                y: 6,
            })
            .unwrap();
        assert_eq!(message["kind"], "down");
        assert_eq!(core.queued(), 1);
        assert_eq!(core.cursor_pos(), (5, 6));
        let tick = core.tick(250);
        assert_eq!(tick["type"], "tick");
        assert_eq!(core.queued(), 2);
    }

    #[test]
    fn legacy_args_never_contain_token() {
        let mut config = HostConfig {
            runtime_bin: Some(PathBuf::from("/bin/runtime")),
            shell_dir: Some(PathBuf::from("/shell")),
            roots: vec![PathBuf::from("/home/operator"), PathBuf::from("/media")],
            token_env: Some("TOK".to_string()),
            ..HostConfig::default()
        };
        std::env::set_var("TOK", "super-secret-token");
        let args = legacy_runtime_args(&config, &["pointer:down:1,2".to_string()]).unwrap();
        assert!(!args.iter().any(|arg| arg.contains("super-secret-token")));
        assert!(args.windows(2).any(|w| w == ["--token-fd", "3"]));
        // Only the first root is passed today.
        assert!(args.iter().any(|arg| arg == "/home/operator"));
        assert!(!args.iter().any(|arg| arg == "/media"));
        config.token_env = None;
        std::env::remove_var("TOK");
    }
}
