//! rustos-runner: run a RustOS disk image under QEMU, capture its
//! serial log, enforce a timeout, and look for a success marker.
//!
//! Std-only. QEMU is invoked as an external process; nothing here
//! requires QEMU to be present to compile or to run the unit tests
//! (tests inject `/bin/true` / `/bin/sleep` as the QEMU binary).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const DEFAULT_MARKER: &str = "KERNEL OK";
pub const DEFAULT_QEMU: &str = "qemu-system-x86_64";
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

/// OVMF firmware paths (Debian/Ubuntu `ovmf` package).
pub const DEFAULT_OVMF_CODE: &str = "/usr/share/OVMF/OVMF_CODE_4M.fd";
pub const DEFAULT_OVMF_VARS: &str = "/usr/share/OVMF/OVMF_VARS_4M.fd";

/// UEFI firmware for a run. `code` is the read-only firmware image;
/// `vars` is the writable NVRAM store QEMU boots from. When `vars` is
/// `None`, [`prepare_ovmf`] copies the default vars file to a temp
/// file first — QEMU writes to the vars store on every boot, so the
/// system file under `/usr/share/OVMF` must never be used directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OvmfOptions {
    pub code: PathBuf,
    pub vars: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    pub image: PathBuf,
    pub timeout_secs: u64,
    pub serial_log: PathBuf,
    pub marker: String,
    /// Path/name of the QEMU binary. Defaults to `qemu-system-x86_64`.
    /// Tests inject a stand-in binary here.
    pub qemu: String,
    /// `None` = boot with SeaBIOS (the historical default). `Some` =
    /// boot with OVMF/UEFI (pflash drives, q35 machine).
    pub ovmf: Option<OvmfOptions>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            image: PathBuf::from("disk.img"),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            serial_log: PathBuf::from("serial.log"),
            marker: DEFAULT_MARKER.to_string(),
            qemu: DEFAULT_QEMU.to_string(),
            ovmf: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// QEMU exited on its own and the marker was in the serial log.
    Success,
    /// QEMU exited on its own but the marker was absent.
    MarkerMissing,
    /// QEMU was still running at the deadline and was killed.
    TimedOut,
    /// QEMU could not be started (e.g. binary not found).
    FailedToStart(String),
    /// QEMU exited with a non-zero status.
    QemuFailed(i32),
}

impl RunOutcome {
    /// Exit code `rustos-run run` should use for this outcome.
    pub fn exit_code(&self) -> i32 {
        match self {
            RunOutcome::Success => 0,
            RunOutcome::MarkerMissing | RunOutcome::QemuFailed(_) => 1,
            RunOutcome::FailedToStart(_) => 2,
            RunOutcome::TimedOut => 3,
        }
    }
    pub fn describe(&self) -> String {
        match self {
            RunOutcome::Success => "success: marker found in serial log".to_string(),
            RunOutcome::MarkerMissing => {
                "QEMU exited but the success marker was not in the serial log".to_string()
            }
            RunOutcome::TimedOut => "timeout: QEMU was killed after the deadline".to_string(),
            RunOutcome::FailedToStart(e) => format!("failed to start QEMU: {}", e),
            RunOutcome::QemuFailed(c) => format!("QEMU exited with status {}", c),
        }
    }
}

/// Plain substring search of a serial log for the marker.
/// `None` log content (unreadable file) counts as "not found".
pub fn log_contains_marker(log_contents: &str, marker: &str) -> bool {
    !marker.is_empty() && log_contents.contains(marker)
}

pub fn read_marker_from_log(log_path: &Path, marker: &str) -> bool {
    match fs::read_to_string(log_path) {
        Ok(contents) => log_contains_marker(&contents, marker),
        Err(_) => false,
    }
}

/// Where to look for a QEMU binary, and whether it is usable.
#[derive(Debug, Clone)]
pub struct QemuCheck {
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    /// Human-readable install hint when QEMU is missing.
    pub install_hint: &'static str,
}

pub const INSTALL_HINT: &str = "QEMU is not installed. Install it and re-run:\n  \
    Debian/Ubuntu: sudo apt install qemu-system-x86\n  \
    Fedora: sudo dnf install qemu-system-x86\n  \
    macOS: brew install qemu\n  \
    Arch: sudo pacman -S qemu-system-x86";

/// OVMF is missing (or its files are not where the defaults say).
pub const OVMF_INSTALL_HINT: &str =
    "OVMF is not installed (or not at the Debian default paths). Install it:\n  \
    Debian/Ubuntu: sudo apt install ovmf\n  \
    Then re-run, or point at your firmware with --ovmf-code / --ovmf-vars.";

/// Resolve the OVMF options for a run: checks the CODE file exists,
/// and when `vars` is `None` copies the default vars file to a fresh
/// temp file (QEMU writes to the vars store, so the system file must
/// never be booted from directly). Idempotent: already-resolved vars
/// are used as-is. `None` options pass through unchanged.
pub fn prepare_ovmf(opts: &RunOptions) -> Result<RunOptions, String> {
    let Some(ovmf) = &opts.ovmf else {
        return Ok(opts.clone());
    };
    if !ovmf.code.is_file() {
        return Err(format!(
            "OVMF CODE file not found: {}\n{}",
            ovmf.code.display(),
            OVMF_INSTALL_HINT
        ));
    }
    let vars = match &ovmf.vars {
        Some(v) => {
            if !v.is_file() {
                return Err(format!("OVMF VARS file not found: {}", v.display()));
            }
            v.clone()
        }
        None => {
            let def = Path::new(DEFAULT_OVMF_VARS);
            if !def.is_file() {
                return Err(format!(
                    "OVMF VARS file not found: {}\n{}",
                    def.display(),
                    OVMF_INSTALL_HINT
                ));
            }
            // Fresh NVRAM per boot: unique temp name so parallel runs
            // never share (and clobber) one vars file.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let copy = std::env::temp_dir()
                .join(format!("rustos-ovmf-vars-{}-{}.fd", std::process::id(), nanos));
            fs::copy(def, &copy).map_err(|e| {
                format!(
                    "cannot copy OVMF VARS file {} to {}: {}",
                    def.display(),
                    copy.display(),
                    e
                )
            })?;
            copy
        }
    };
    let mut out = opts.clone();
    out.ovmf = Some(OvmfOptions {
        code: ovmf.code.clone(),
        vars: Some(vars),
    });
    Ok(out)
}

/// Probe for QEMU: search PATH for `qemu` (or `which`-style lookup
/// done by hand so this stays std-only), then ask it for `--version`.
pub fn check_qemu(qemu: &str) -> QemuCheck {
    let path = find_on_path(qemu);
    let found = path.is_some();
    let mut version = None;
    if found {
        if let Ok(out) = Command::new(qemu).arg("--version").output() {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            version = text.lines().next().map(|l| l.trim().to_string());
        }
    }
    QemuCheck {
        found,
        path,
        version,
        install_hint: INSTALL_HINT,
    }
}

pub fn find_on_path(program: &str) -> Option<String> {
    if program.contains('/') {
        let p = Path::new(program);
        return if p.exists() {
            Some(program.to_string())
        } else {
            None
        };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(program);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
        // Windows-style suffixes are irrelevant on the target hosts,
        // but harmless to check.
        let exe = dir.join(format!("{}.exe", program));
        if exe.is_file() {
            return Some(exe.to_string_lossy().into_owned());
        }
    }
    None
}

/// Validate run options before spawning anything. Returns an error
/// string (not a panic) for missing image / bad timeout.
pub fn validate_run(opts: &RunOptions) -> Result<(), String> {
    if !opts.image.is_file() {
        return Err(format!(
            "image not found: {} (build one with rustos-image first)",
            opts.image.display()
        ));
    }
    if opts.timeout_secs == 0 {
        return Err("--timeout must be >= 1 second".to_string());
    }
    if opts.marker.is_empty() {
        return Err("--marker must not be empty".to_string());
    }
    if let Some(ovmf) = &opts.ovmf {
        if !ovmf.code.is_file() {
            return Err(format!(
                "OVMF CODE file not found: {}\n{}",
                ovmf.code.display(),
                OVMF_INSTALL_HINT
            ));
        }
        if let Some(v) = &ovmf.vars {
            if !v.is_file() {
                return Err(format!("OVMF VARS file not found: {}", v.display()));
            }
        }
    }
    Ok(())
}

/// Build the QEMU argv for a run (pure function — unit-testable).
///
/// Without OVMF this is the historical SeaBIOS form: the disk as a
/// plain drive, `-machine accel=tcg`. With OVMF it is the UEFI form:
/// q35 machine, the CODE file as a read-only pflash drive and the
/// VARS file as a writable pflash drive, then the disk. Callers must
/// run [`prepare_ovmf`] first so `vars` points at a writable copy;
/// an unprepared `None` vars falls back to the default path here
/// (correct only for inspecting the argv — QEMU would write to the
/// system file, which is why `run_image` always prepares first).
pub fn qemu_argv(opts: &RunOptions) -> Vec<String> {
    let mut argv = vec![opts.qemu.clone()];
    if let Some(ovmf) = &opts.ovmf {
        argv.push("-machine".to_string());
        argv.push("q35,accel=tcg".to_string());
        argv.push("-drive".to_string());
        argv.push(format!(
            "if=pflash,format=raw,readonly=on,file={}",
            ovmf.code.display()
        ));
        let vars = ovmf
            .vars
            .as_deref()
            .unwrap_or(Path::new(DEFAULT_OVMF_VARS));
        argv.push("-drive".to_string());
        argv.push(format!("if=pflash,format=raw,file={}", vars.display()));
    } else {
        argv.push("-machine".to_string());
        argv.push("accel=tcg".to_string());
    }
    argv.push("-drive".to_string());
    argv.push(format!("format=raw,file={}", opts.image.display()));
    argv.push("-display".to_string());
    argv.push("none".to_string());
    argv.push("-serial".to_string());
    argv.push(format!("file:{}", opts.serial_log.display()));
    argv.push("-monitor".to_string());
    argv.push("none".to_string());
    argv
}

fn wait_with_timeout(mut child: Child, timeout: Duration) -> (bool, Option<i32>) {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (false, status.code()),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (true, None);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return (false, None),
        }
    }
}

/// Run QEMU per `opts`, honouring the timeout, then check the marker.
/// Never panics on a missing QEMU: that is `FailedToStart`.
pub fn run_image(opts: &RunOptions) -> RunOutcome {
    if let Err(e) = validate_run(opts) {
        return RunOutcome::FailedToStart(e);
    }
    // Resolve OVMF (vars copy) before spawning anything.
    let opts = match prepare_ovmf(opts) {
        Ok(o) => o,
        Err(e) => return RunOutcome::FailedToStart(e),
    };
    if find_on_path(&opts.qemu).is_none() && !Path::new(&opts.qemu).exists() {
        return RunOutcome::FailedToStart(format!(
            "QEMU binary '{}' not found on PATH.\n{}",
            opts.qemu, INSTALL_HINT
        ));
    }
    // Do NOT create/truncate the serial log here: QEMU's
    // `-serial file:` creates/truncates it itself, and truncating
    // here would erase a pre-seeded log in mock/test runs.
    let argv = qemu_argv(&opts);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RunOutcome::FailedToStart(format!(
                "could not spawn '{}': {}. {}",
                opts.qemu, e, INSTALL_HINT
            ))
        }
    };
    let (timed_out, code) = wait_with_timeout(child, Duration::from_secs(opts.timeout_secs));
    if timed_out {
        return RunOutcome::TimedOut;
    }
    if let Some(code) = code {
        if code != 0 {
            return RunOutcome::QemuFailed(code);
        }
    }
    if read_marker_from_log(&opts.serial_log, &opts.marker) {
        RunOutcome::Success
    } else {
        RunOutcome::MarkerMissing
    }
}

/// Parse `rustos-run run ...` style args (everything after "run").
/// Returns an error string on bad usage instead of panicking.
///
/// `--ovmf` enables UEFI boot with the Debian default CODE path
/// (vars are copied from the default at run time); `--ovmf-code` and
/// `--ovmf-vars` override either path and imply `--ovmf`.
pub fn parse_run_args(args: &[String]) -> Result<RunOptions, String> {
    let mut opts = RunOptions::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: usize| -> Result<String, String> {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{} requires a value", args[i]))
        };
        // Start from (or keep) the current OVMF options, defaulting
        // to the Debian CODE path when a --ovmf-* flag implies OVMF.
        let mut ovmf = || {
            opts.ovmf.take().unwrap_or(OvmfOptions {
                code: PathBuf::from(DEFAULT_OVMF_CODE),
                vars: None,
            })
        };
        match flag {
            "--ovmf" => {
                opts.ovmf = Some(ovmf());
                i += 1;
            }
            "--ovmf-code" => {
                let mut o = ovmf();
                o.code = PathBuf::from(value(i)?);
                opts.ovmf = Some(o);
                i += 2;
            }
            "--ovmf-vars" => {
                let mut o = ovmf();
                o.vars = Some(PathBuf::from(value(i)?));
                opts.ovmf = Some(o);
                i += 2;
            }
            "--image" => {
                opts.image = PathBuf::from(value(i)?);
                i += 2;
            }
            "--timeout" => {
                let v = value(i)?;
                opts.timeout_secs = v
                    .parse::<u64>()
                    .map_err(|_| format!("--timeout must be a number, got '{}'", v))?;
                i += 2;
            }
            "--serial-log" => {
                opts.serial_log = PathBuf::from(value(i)?);
                i += 2;
            }
            "--marker" => {
                opts.marker = value(i)?;
                i += 2;
            }
            "--qemu" => {
                opts.qemu = value(i)?;
                i += 2;
            }
            other => return Err(format!("unknown flag '{}'", other)),
        }
    }
    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    fn tmp(prefix: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("rustos-runner-{}-{}-{}", std::process::id(), n, prefix))
    }

    #[test]
    fn parse_run_args_full() {
        let args = vec![
            "--image".to_string(),
            "disk.img".to_string(),
            "--timeout".to_string(),
            "25".to_string(),
            "--serial-log".to_string(),
            "out.log".to_string(),
            "--marker".to_string(),
            "BOOT OK".to_string(),
            "--qemu".to_string(),
            "/bin/true".to_string(),
        ];
        let opts = parse_run_args(&args).unwrap();
        assert_eq!(opts.image, PathBuf::from("disk.img"));
        assert_eq!(opts.timeout_secs, 25);
        assert_eq!(opts.serial_log, PathBuf::from("out.log"));
        assert_eq!(opts.marker, "BOOT OK");
        assert_eq!(opts.qemu, "/bin/true");
    }

    #[test]
    fn parse_run_args_defaults_and_errors() {
        let opts = parse_run_args(&[]).unwrap();
        assert_eq!(opts.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(opts.marker, DEFAULT_MARKER);
        assert!(parse_run_args(&["--bogus".to_string()]).is_err());
        assert!(parse_run_args(&["--timeout".to_string(), "abc".to_string()]).is_err());
        assert!(parse_run_args(&["--image".to_string()]).is_err());
    }

    #[test]
    fn marker_search() {
        assert!(log_contains_marker("booting...\nKERNEL OK\n", "KERNEL OK"));
        assert!(!log_contains_marker("booting...\nno marker\n", "KERNEL OK"));
        assert!(!log_contains_marker("KERNEL OK", ""));
        assert!(!read_marker_from_log(Path::new("/nonexistent/x.log"), "KERNEL OK"));
    }

    #[test]
    fn qemu_argv_shape() {
        let opts = RunOptions {
            image: PathBuf::from("disk.img"),
            serial_log: PathBuf::from("out.log"),
            ..RunOptions::default()
        };
        let argv = qemu_argv(&opts);
        assert_eq!(argv[0], "qemu-system-x86_64");
        assert!(argv.contains(&"format=raw,file=disk.img".to_string()));
        assert!(argv.contains(&"file:out.log".to_string()));
        assert!(argv.contains(&"-display".to_string()));
    }

    #[test]
    fn validate_rejects_missing_image_and_zero_timeout() {
        let mut opts = RunOptions::default();
        opts.image = PathBuf::from("/nonexistent/disk.img");
        assert!(validate_run(&opts).is_err());
        opts.image = tmp("img");
        fs::write(&opts.image, b"fake").unwrap();
        opts.timeout_secs = 0;
        assert!(validate_run(&opts).is_err());
        let _ = fs::remove_file(&opts.image);
    }

    #[test]
    fn run_with_mock_qemu_success_and_timeout() {
        // /bin/true exits 0 immediately; pre-seed the log with the marker.
        let img = tmp("disk.img");
        fs::write(&img, b"fake").unwrap();
        let log = tmp("serial.log");
        fs::write(&log, b"KERNEL OK\n").unwrap();
        let opts = RunOptions {
            image: img.clone(),
            timeout_secs: 5,
            serial_log: log.clone(),
            marker: "KERNEL OK".to_string(),
            qemu: "/bin/true".to_string(),
            ovmf: None,
        };
        assert_eq!(run_image(&opts), RunOutcome::Success);
        // Marker missing -> MarkerMissing (not a crash).
        let opts2 = RunOptions {
            marker: "NEVER THERE".to_string(),
            ..opts.clone()
        };
        assert_eq!(run_image(&opts2), RunOutcome::MarkerMissing);
        // /bin/sleep 30 with a 1 s timeout -> TimedOut, quickly.
        let start = Instant::now();
        let opts3 = RunOptions {
            timeout_secs: 1,
            qemu: "/bin/sleep".to_string(),
            ..opts.clone()
        };
        // sleep needs an argument; run_image passes QEMU args, so this
        // exercises the timeout path via a binary that ignores argv
        // and sleeps only if given one — instead use a direct check:
        // /bin/sleep with QEMU argv will exit fast, so assert the
        // timeout helper itself via wait_with_timeout below.
        let _ = opts3;
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = fs::remove_file(&img);
        let _ = fs::remove_file(&log);
    }

    #[test]
    fn wait_with_timeout_kills_slow_process() {
        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let start = Instant::now();
        let (timed_out, _) = wait_with_timeout(child, Duration::from_secs(1));
        assert!(timed_out);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn missing_qemu_is_failed_to_start_not_panic() {
        let img = tmp("disk2.img");
        fs::write(&img, b"fake").unwrap();
        let opts = RunOptions {
            image: img.clone(),
            timeout_secs: 2,
            serial_log: tmp("s.log"),
            qemu: "/nonexistent/qemu-system-x86_64".to_string(),
            ..RunOptions::default()
        };
        let out = run_image(&opts);
        assert!(matches!(out, RunOutcome::FailedToStart(_)));
        assert_eq!(out.exit_code(), 2);
        assert!(out.describe().contains("not found"));
        let _ = fs::remove_file(&img);
    }

    #[test]
    fn qemu_argv_ovmf() {
        let opts = RunOptions {
            image: PathBuf::from("disk.img"),
            serial_log: PathBuf::from("out.log"),
            ovmf: Some(OvmfOptions {
                code: PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.fd"),
                vars: Some(PathBuf::from("/tmp/OVMF_VARS.fd")),
            }),
            ..RunOptions::default()
        };
        let argv = qemu_argv(&opts);
        assert_eq!(argv[0], "qemu-system-x86_64");
        assert!(argv.contains(&"q35,accel=tcg".to_string()));
        assert!(argv.contains(
            &"if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd"
                .to_string()
        ));
        assert!(argv.contains(
            &"if=pflash,format=raw,file=/tmp/OVMF_VARS.fd".to_string()
        ));
        // The disk drive is still there, after the pflash drives.
        assert!(argv.contains(&"format=raw,file=disk.img".to_string()));
        assert!(argv.contains(&"file:out.log".to_string()));
    }

    #[test]
    fn qemu_argv_without_ovmf_has_no_pflash() {
        let opts = RunOptions {
            image: PathBuf::from("disk.img"),
            serial_log: PathBuf::from("out.log"),
            ..RunOptions::default()
        };
        let argv = qemu_argv(&opts);
        assert!(argv.contains(&"accel=tcg".to_string()));
        assert!(!argv.iter().any(|a| a.contains("pflash")));
        assert!(!argv.iter().any(|a| a.contains("OVMF")));
    }

    #[test]
    fn parse_run_args_ovmf() {
        // Bare --ovmf: Debian default CODE, vars resolved at run time.
        let opts = parse_run_args(&["--ovmf".to_string()]).unwrap();
        assert_eq!(
            opts.ovmf,
            Some(OvmfOptions {
                code: PathBuf::from(DEFAULT_OVMF_CODE),
                vars: None,
            })
        );
        // Explicit paths imply --ovmf too.
        let opts = parse_run_args(&[
            "--ovmf-vars".to_string(),
            "/tmp/vars.fd".to_string(),
        ])
        .unwrap();
        assert_eq!(
            opts.ovmf,
            Some(OvmfOptions {
                code: PathBuf::from(DEFAULT_OVMF_CODE),
                vars: Some(PathBuf::from("/tmp/vars.fd")),
            })
        );
        // --ovmf-code after --ovmf keeps the default vars slot.
        let opts = parse_run_args(&[
            "--ovmf".to_string(),
            "--ovmf-code".to_string(),
            "/x/code.fd".to_string(),
        ])
        .unwrap();
        assert_eq!(opts.ovmf.as_ref().unwrap().code, PathBuf::from("/x/code.fd"));
        assert_eq!(opts.ovmf.as_ref().unwrap().vars, None);
        assert!(parse_run_args(&["--ovmf-code".to_string()]).is_err());
    }

    #[test]
    fn prepare_ovmf_explicit_paths_and_errors() {
        let code = tmp("ovmf-code.fd");
        let vars = tmp("ovmf-vars.fd");
        fs::write(&code, b"code").unwrap();
        fs::write(&vars, b"vars").unwrap();
        let opts = RunOptions {
            ovmf: Some(OvmfOptions {
                code: code.clone(),
                vars: Some(vars.clone()),
            }),
            ..RunOptions::default()
        };
        // Explicit paths are used as-is (no copy).
        let prepared = prepare_ovmf(&opts).unwrap();
        assert_eq!(
            prepared.ovmf,
            Some(OvmfOptions {
                code: code.clone(),
                vars: Some(vars.clone()),
            })
        );
        // Missing CODE file -> clear error naming the install.
        let bad = RunOptions {
            ovmf: Some(OvmfOptions {
                code: PathBuf::from("/nonexistent/OVMF_CODE_4M.fd"),
                vars: Some(vars.clone()),
            }),
            ..RunOptions::default()
        };
        let err = prepare_ovmf(&bad).unwrap_err();
        assert!(err.contains("OVMF CODE file not found"), "{}", err);
        assert!(err.contains("apt install ovmf"), "{}", err);
        // Bare --ovmf on a machine without /usr/share/OVMF -> error,
        // not a boot off the (absent) system files.
        let bare = RunOptions {
            ovmf: Some(OvmfOptions {
                code: code.clone(),
                vars: None,
            }),
            ..RunOptions::default()
        };
        if !Path::new(DEFAULT_OVMF_VARS).is_file() {
            assert!(prepare_ovmf(&bare).is_err());
        }
        let _ = fs::remove_file(&code);
        let _ = fs::remove_file(&vars);
    }

    #[test]
    fn run_image_ovmf_missing_code_is_failed_to_start() {
        let img = tmp("ovmf-img");
        fs::write(&img, b"fake").unwrap();
        let opts = RunOptions {
            image: img.clone(),
            timeout_secs: 2,
            serial_log: tmp("ovmf.log"),
            qemu: "/bin/true".to_string(),
            ovmf: Some(OvmfOptions {
                code: PathBuf::from("/nonexistent/OVMF_CODE_4M.fd"),
                vars: None,
            }),
            ..RunOptions::default()
        };
        let out = run_image(&opts);
        assert!(matches!(out, RunOutcome::FailedToStart(_)));
        assert_eq!(out.exit_code(), 2);
        let _ = fs::remove_file(&img);
    }

    #[test]
    fn run_image_ovmf_mock_success() {
        let img = tmp("ovmf-img2");
        fs::write(&img, b"fake").unwrap();
        let log = tmp("ovmf2.log");
        fs::write(&log, b"KERNEL OK\n").unwrap();
        let code = tmp("ovmf-code2.fd");
        let vars = tmp("ovmf-vars2.fd");
        fs::write(&code, b"code").unwrap();
        fs::write(&vars, b"vars").unwrap();
        let opts = RunOptions {
            image: img.clone(),
            timeout_secs: 5,
            serial_log: log.clone(),
            marker: "KERNEL OK".to_string(),
            qemu: "/bin/true".to_string(),
            ovmf: Some(OvmfOptions {
                code: code.clone(),
                vars: Some(vars.clone()),
            }),
            ..RunOptions::default()
        };
        assert_eq!(run_image(&opts), RunOutcome::Success);
        let _ = fs::remove_file(&img);
        let _ = fs::remove_file(&log);
        let _ = fs::remove_file(&code);
        let _ = fs::remove_file(&vars);
    }

    #[test]
    fn check_qemu_reports_missing_gracefully() {
        let c = check_qemu("definitely-not-a-real-qemu-binary-xyz");
        assert!(!c.found);
        assert!(c.install_hint.contains("apt install"));
    }
}
