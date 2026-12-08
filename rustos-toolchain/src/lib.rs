//! `rustos-toolchain`: check (and install) everything needed to build a
//! Rust operating system on this machine.
//!
//! Standard library only — no external crates — so this tool can be built
//! before any other OS piece exists, even on a machine with a bare `cargo`
//! install.
//!
//! What it checks:
//!
//! * `rustc` / `cargo` present and new enough.
//! * The bare-metal Rust targets `x86_64-unknown-none` (kernel) and
//!   `x86_64-unknown-uefi` (UEFI bootloader) installed via rustup.
//! * The `llvm-tools-preview` and `rust-src` components (needed by the
//!   `bootloader` crate's build script, which builds its own UEFI/BIOS
//!   stages with nightly + `rust-src`).
//! * Host tools: `qemu-system-x86_64` (to boot the image), `nasm`
//!   (optional, for hand-written assembly stubs), `objcopy` / `ld`.
//!
//! A missing item is never fatal to the report itself: `check` / `doctor`
//! report it and exit non-zero, `install` runs the matching
//! `rustup target add` / `rustup component add` commands for it.

use std::env;
use std::fmt;
use std::path::PathBuf;
use std::process::Command;

/// Rust targets a RustOS build needs.
pub const REQUIRED_TARGETS: &[&str] = &["x86_64-unknown-none", "x86_64-unknown-uefi"];

/// Rustup components a RustOS build needs.
///
/// `llvm-tools-preview` provides `llvm-objcopy` (used to turn the kernel
/// ELF into a flat binary when needed); `rust-src` is required by the
/// `bootloader` crate's build script, which compiles its UEFI/BIOS stages
/// with `-Zbuild-std`.
pub const REQUIRED_COMPONENTS: &[&str] = &["llvm-tools-preview", "rust-src"];

/// Oldest rustc this tooling is expected to work with.
///
/// The kernel itself needs a *nightly* toolchain for the
/// `extern "x86-interrupt"` ABI (see `rustos-kernel`), but the checks in
/// this crate only need a reasonably modern stable rustc.
pub const MIN_RUSTC: Version = Version {
    major: 1,
    minor: 85,
    patch: 0,
    pre: None,
};

/// A parsed `major.minor.patch[-pre]` version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Pre-release tag, e.g. `Some("nightly")` for `1.102.0-nightly`.
    pub pre: Option<String>,
}

impl Version {
    /// `true` when this is a nightly-style pre-release version.
    pub fn is_nightly(&self) -> bool {
        matches!(self.pre.as_deref(), Some("nightly"))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pre {
            Some(pre) => write!(f, "{}.{}.{}-{}", self.major, self.minor, self.patch, pre),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

/// Parse the version out of `rustc --version` / `cargo --version` output.
///
/// Accepts `rustc 1.99.1 (58cf8f9c3 2026-10-13)`,
/// `cargo 1.99.1 (5f94df478 2026-08-27)` and
/// `rustc 1.102.0-nightly (c7d5ba59d 2026-11-20)`.
/// Returns `None` for anything that does not carry a `X.Y.Z` token.
pub fn parse_version(output: &str) -> Option<Version> {
    let token = output.split_whitespace().nth(1)?;
    let (numbers, pre) = match token.split_once('-') {
        Some((numbers, pre)) => (numbers, Some(pre.to_string())),
        None => (token, None),
    };
    let mut parts = numbers.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
        pre,
    })
}

/// Parse `rustup target list --installed` output: one target per line.
pub fn parse_installed_list(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse `rustup target list` output: only lines marked `(installed)` count.
///
/// Example lines: `x86_64-unknown-none (installed)`,
/// `x86_64-unknown-uefi` (not installed, no marker).
pub fn parse_target_list(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter_map(|line| line.strip_suffix("(installed)"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Find an executable on `PATH`, like the shell's `which`.
/// Returns the full path when found and executable.
pub fn which(program: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Run a program and return its stdout as a string, or `None` on any failure.
pub fn run_capture(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Status of one checked item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStatus {
    /// Program / target / component name.
    pub name: String,
    /// Whether it was found / installed.
    pub found: bool,
    /// Detected version, when one could be read.
    pub version: Option<String>,
    /// Full path, for host programs.
    pub path: Option<String>,
    /// What to do when it is missing.
    pub hint: String,
}

impl ToolStatus {
    fn found(name: &str, version: Option<String>, path: Option<String>) -> Self {
        Self {
            name: name.to_string(),
            found: true,
            version,
            path,
            hint: String::new(),
        }
    }

    fn missing(name: &str, hint: &str) -> Self {
        Self {
            name: name.to_string(),
            found: false,
            version: None,
            path: None,
            hint: hint.to_string(),
        }
    }
}

/// The full environment report produced by [`check_environment`].
#[derive(Debug, Clone)]
pub struct Report {
    pub rustc: ToolStatus,
    pub cargo: ToolStatus,
    pub rustup: ToolStatus,
    /// One entry per [`REQUIRED_TARGETS`] entry.
    pub targets: Vec<ToolStatus>,
    /// One entry per [`REQUIRED_COMPONENTS`] entry.
    pub components: Vec<ToolStatus>,
    /// Host tools: qemu, nasm, objcopy, ld.
    pub tools: Vec<ToolStatus>,
    /// `true` only when every *required* item was found.
    ///
    /// `qemu-system-x86_64` and `nasm` are useful but not required to
    /// *build* anything, so they do not affect `ok`.
    pub ok: bool,
    /// Human-readable list of what is missing and how to fix it.
    pub problems: Vec<String>,
}

impl Report {
    /// Rust targets from [`REQUIRED_TARGETS`] that are not installed.
    pub fn missing_targets(&self) -> Vec<String> {
        self.targets
            .iter()
            .filter(|t| !t.found)
            .map(|t| t.name.clone())
            .collect()
    }

    /// Rustup components from [`REQUIRED_COMPONENTS`] that are not installed.
    pub fn missing_components(&self) -> Vec<String> {
        self.components
            .iter()
            .filter(|t| !t.found)
            .map(|t| t.name.clone())
            .collect()
    }
}

/// Run every check and return the report. Never panics on a missing tool:
/// a missing tool is reported, not fatal.
pub fn check_environment() -> Report {
    let mut problems = Vec::new();

    let rustc_version = run_capture("rustc", &["--version"]);
    let rustc = match &rustc_version {
        Some(out) => match parse_version(out) {
            Some(v) => {
                if v < MIN_RUSTC {
                    problems.push(format!(
                        "rustc {} is older than the minimum supported {}",
                        v, MIN_RUSTC
                    ));
                }
                ToolStatus::found("rustc", Some(v.to_string()), which("rustc").map(|p| path_string(&p)))
            }
            None => ToolStatus::missing("rustc", "could not parse `rustc --version` output"),
        },
        None => {
            problems.push("rustc not found on PATH".to_string());
            ToolStatus::missing(
                "rustc",
                "install Rust via https://rustup.rs and make sure ~/.cargo/bin is on PATH",
            )
        }
    };

    let cargo_version = run_capture("cargo", &["--version"]);
    let cargo = match &cargo_version {
        Some(out) => match parse_version(out) {
            Some(v) => ToolStatus::found("cargo", Some(v.to_string()), which("cargo").map(|p| path_string(&p))),
            None => ToolStatus::missing("cargo", "could not parse `cargo --version` output"),
        },
        None => {
            problems.push("cargo not found on PATH".to_string());
            ToolStatus::missing("cargo", "install Rust via https://rustup.rs")
        }
    };

    let rustup = match which("rustup") {
        Some(path) => ToolStatus::found("rustup", None, Some(path_string(&path))),
        None => {
            problems.push("rustup not found on PATH (needed to install targets)".to_string());
            ToolStatus::missing("rustup", "install Rust via https://rustup.rs")
        }
    };

    // Installed targets / components, via rustup when available.
    let installed_targets = run_capture("rustup", &["target", "list", "--installed"])
        .map(|out| parse_installed_list(&out))
        .unwrap_or_default();
    let installed_components = run_capture("rustup", &["component", "list", "--installed"])
        .map(|out| parse_installed_list(&out))
        .unwrap_or_default();

    let mut targets = Vec::new();
    for target in REQUIRED_TARGETS {
        if installed_targets.iter().any(|t| t.as_str() == *target) {
            targets.push(ToolStatus::found(target, None, None));
        } else {
            problems.push(format!("Rust target {target} is not installed"));
            targets.push(ToolStatus::missing(
                target,
                &format!("run `rustup target add {target}`"),
            ));
        }
    }

    let mut components = Vec::new();
    for component in REQUIRED_COMPONENTS {
        // `rustup component list --installed` prints installed components
        // under their installed names, which differ from the install
        // names: `llvm-tools-preview` shows up as
        // `llvm-tools-x86_64-unknown-linux-gnu`, while `rust-src` shows
        // up as plain `rust-src`. Match both forms.
        let found = installed_components.iter().any(|c| {
            if *component == "llvm-tools-preview" {
                c == "llvm-tools-preview" || c.starts_with("llvm-tools-")
            } else {
                c.as_str() == *component || c.starts_with(&format!("{component}-"))
            }
        });
        if found {
            components.push(ToolStatus::found(component, None, None));
        } else {
            problems.push(format!("Rust component {component} is not installed"));
            components.push(ToolStatus::missing(
                component,
                &format!("run `rustup component add {component}`"),
            ));
        }
    }

    // Host tools. qemu and nasm are optional (build works without them);
    // objcopy and ld are needed for image work, so they count as problems.
    let mut tools = Vec::new();
    for (name, required, hint) in [
        ("qemu-system-x86_64", false, "install QEMU to boot the disk image (e.g. `sudo apt install qemu-system-x86`)"),
        ("nasm", false, "install nasm for hand-written assembly stubs (`sudo apt install nasm`)"),
        ("objcopy", true, "install binutils (`sudo apt install binutils`)"),
        ("ld", true, "install binutils (`sudo apt install binutils`)"),
    ] {
        match which(name) {
            Some(path) => tools.push(ToolStatus::found(name, None, Some(path_string(&path)))),
            None => {
                if required {
                    problems.push(format!("host tool {name} not found on PATH"));
                }
                tools.push(ToolStatus::missing(name, hint));
            }
        }
    }

    let ok = problems.is_empty()
        // qemu/nasm problems are never pushed above, but keep the rule
        // explicit: ok means rustc/cargo/rustup/targets/components/objcopy/ld.
        && rustc.found
        && cargo.found
        && targets.iter().all(|t| t.found)
        && components.iter().all(|t| t.found);

    Report {
        rustc,
        cargo,
        rustup,
        targets,
        components,
        tools,
        ok,
        problems,
    }
}

fn path_string(path: &PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

/// The `rustup` commands that would install everything [`Report`] says is
/// missing. Each inner `Vec` is one command (program first).
/// Used by `install --dry-run` and by the tests; [`install_missing`] runs them.
pub fn install_commands(report: &Report) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let missing_targets = report.missing_targets();
    if !missing_targets.is_empty() {
        let mut cmd = vec!["rustup".to_string(), "target".to_string(), "add".to_string()];
        cmd.extend(missing_targets);
        commands.push(cmd);
    }
    let missing_components = report.missing_components();
    if !missing_components.is_empty() {
        let mut cmd = vec![
            "rustup".to_string(),
            "component".to_string(),
            "add".to_string(),
        ];
        cmd.extend(missing_components);
        commands.push(cmd);
    }
    commands
}

/// Outcome of running one install command.
#[derive(Debug, Clone)]
pub struct InstallStep {
    pub command: Vec<String>,
    pub success: bool,
    pub output: String,
}

/// Run the commands from [`install_commands`].
///
/// With `dry_run` set, commands are only reported, never executed.
/// Returns one [`InstallStep`] per command (empty when nothing is missing).
pub fn install_missing(report: &Report, dry_run: bool) -> Vec<InstallStep> {
    install_commands(report)
        .into_iter()
        .map(|command| {
            if dry_run {
                return InstallStep {
                    command,
                    success: true,
                    output: "(dry run — not executed)".to_string(),
                };
            }
            let output = Command::new(&command[0])
                .args(&command[1..])
                .output();
            match output {
                Ok(out) => {
                    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                    text.push_str(&String::from_utf8_lossy(&out.stderr));
                    InstallStep {
                        command,
                        success: out.status.success(),
                        output: text.trim().to_string(),
                    }
                }
                Err(e) => InstallStep {
                    command,
                    success: false,
                    output: format!("failed to run command: {e}"),
                },
            }
        })
        .collect()
}

/// Escape a string for inclusion in JSON output.
pub fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

fn tool_json(t: &ToolStatus) -> String {
    let version = t
        .version
        .as_deref()
        .map(|v| format!("\"{}\"", escape_json(v)))
        .unwrap_or_else(|| "null".to_string());
    let path = t
        .path
        .as_deref()
        .map(|p| format!("\"{}\"", escape_json(p)))
        .unwrap_or_else(|| "null".to_string());
    format!(
        "{{\"name\":\"{}\",\"found\":{},\"version\":{},\"path\":{},\"hint\":\"{}\"}}",
        escape_json(&t.name),
        t.found,
        version,
        path,
        escape_json(&t.hint),
    )
}

/// Render a [`Report`] as a single JSON object (hand-rolled: std only).
pub fn to_json(report: &Report) -> String {
    let targets: Vec<String> = report.targets.iter().map(tool_json).collect();
    let components: Vec<String> = report.components.iter().map(tool_json).collect();
    let tools: Vec<String> = report.tools.iter().map(tool_json).collect();
    let problems: Vec<String> = report
        .problems
        .iter()
        .map(|p| format!("\"{}\"", escape_json(p)))
        .collect();
    format!(
        "{{\"ok\":{},\"rustc\":{},\"cargo\":{},\"rustup\":{},\"targets\":[{}],\"components\":[{}],\"tools\":[{}],\"problems\":[{}]}}",
        report.ok,
        tool_json(&report.rustc),
        tool_json(&report.cargo),
        tool_json(&report.rustup),
        targets.join(","),
        components.join(","),
        tools.join(","),
        problems.join(","),
    )
}

fn tool_plain(t: &ToolStatus) -> String {
    let status = if t.found { "found " } else { "MISSING" };
    let version = t
        .version
        .as_deref()
        .map(|v| format!(" {v}"))
        .unwrap_or_default();
    let path = t
        .path
        .as_deref()
        .map(|p| format!(" ({p})"))
        .unwrap_or_default();
    let hint = if t.found {
        String::new()
    } else {
        format!(" — {}", t.hint)
    };
    format!("  [{status}] {}{version}{path}{hint}", t.name)
}

/// Render a [`Report`] as human-readable plain text.
pub fn to_plain(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(if report.ok {
        "RustOS toolchain: OK\n"
    } else {
        "RustOS toolchain: PROBLEMS FOUND\n"
    });
    out.push_str(&format!("{}\n", tool_plain(&report.rustc)));
    out.push_str(&format!("{}\n", tool_plain(&report.cargo)));
    out.push_str(&format!("{}\n", tool_plain(&report.rustup)));
    out.push_str("targets:\n");
    for t in &report.targets {
        out.push_str(&format!("{}\n", tool_plain(t)));
    }
    out.push_str("components:\n");
    for t in &report.components {
        out.push_str(&format!("{}\n", tool_plain(t)));
    }
    out.push_str("host tools:\n");
    for t in &report.tools {
        out.push_str(&format!("{}\n", tool_plain(t)));
    }
    if !report.problems.is_empty() {
        out.push_str("problems:\n");
        for p in &report.problems {
            out.push_str(&format!("  - {p}\n"));
        }
        out.push_str("fix with: rustos-toolchain install\n");
    }
    out
}

/// Extra, actionable advice for `doctor`, beyond the plain report.
pub fn doctor_advice(report: &Report) -> Vec<String> {
    let mut advice = Vec::new();
    if !report.rustc.found || !report.cargo.found {
        advice.push(
            "Install Rust via rustup (https://rustup.rs), then add ~/.cargo/bin to PATH."
                .to_string(),
        );
    }
    if let Some(version) = &report.rustc.version {
        if version.contains("nightly") {
            advice.push(
                "Nightly rustc detected: the kernel needs nightly for the \
                 `extern \"x86-interrupt\"` ABI, so this is the right toolchain for \
                 rustos-kernel (it pins nightly in rust-toolchain.toml)."
                    .to_string(),
            );
        } else {
            advice.push(
                "Stable rustc detected: fine for rustos-toolchain and \
                 rustos-bootloader, but rustos-kernel needs nightly — install it \
                 with `rustup toolchain install nightly` (its rust-toolchain.toml \
                 selects it automatically)."
                    .to_string(),
            );
        }
    }
    if !report.missing_targets().is_empty() {
        advice.push(format!(
            "Missing targets: {} — run `rustos-toolchain install` or `rustup target add {}`.",
            report.missing_targets().join(", "),
            report.missing_targets().join(" "),
        ));
    }
    let qemu = report.tools.iter().find(|t| t.name == "qemu-system-x86_64");
    if matches!(qemu, Some(t) if !t.found) {
        advice.push(
            "QEMU is not installed: you can build everything, but you cannot \
             boot the disk image until QEMU is installed."
                .to_string(),
        );
    }
    advice
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stable_rustc_version() {
        let v = parse_version("rustc 1.99.1 (58cf8f9c3 2026-10-13)").unwrap();
        assert_eq!(v.major, 1);
        assert_eq!(v.minor, 99);
        assert_eq!(v.patch, 1);
        assert_eq!(v.pre, None);
        assert!(!v.is_nightly());
    }

    #[test]
    fn parses_nightly_rustc_version() {
        let v = parse_version("rustc 1.102.0-nightly (c7d5ba59d 2026-11-20)").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (1, 102, 0));
        assert_eq!(v.pre.as_deref(), Some("nightly"));
        assert!(v.is_nightly());
    }

    #[test]
    fn parses_cargo_version() {
        let v = parse_version("cargo 1.99.1 (5f94df478 2026-08-27)").unwrap();
        assert_eq!(v.to_string(), "1.99.1");
    }

    #[test]
    fn rejects_garbage_versions() {
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("rustc"), None);
        assert_eq!(parse_version("rustc 1.99 (no patch)"), None);
        assert_eq!(parse_version("rustc abc.def.ghi"), None);
        assert_eq!(parse_version("rustc 1.2.3.4 (too many parts)"), None);
    }

    #[test]
    fn version_ordering() {
        let old = parse_version("rustc 1.85.0 (x)").unwrap();
        let new = parse_version("rustc 1.99.1 (x)").unwrap();
        assert!(new > old);
        assert!(old < MIN_RUSTC || old == MIN_RUSTC);
        assert!(new > MIN_RUSTC);
    }

    #[test]
    fn parses_installed_target_list() {
        let out = "x86_64-unknown-linux-gnu\nx86_64-unknown-none\nx86_64-unknown-uefi\n";
        let targets = parse_installed_list(out);
        assert!(targets.contains(&"x86_64-unknown-none".to_string()));
        assert!(targets.contains(&"x86_64-unknown-uefi".to_string()));
        assert_eq!(parse_installed_list(""), Vec::<String>::new());
    }

    #[test]
    fn parses_rustup_target_list_with_markers() {
        let out = "x86_64-unknown-linux-gnu (installed)\nx86_64-unknown-none (installed)\nx86_64-unknown-uefi\n";
        let targets = parse_target_list(out);
        assert_eq!(targets, vec!["x86_64-unknown-linux-gnu", "x86_64-unknown-none"]);
    }

    #[test]
    fn missing_targets_detection() {
        let report = Report {
            rustc: ToolStatus::found("rustc", Some("1.99.1".into()), None),
            cargo: ToolStatus::found("cargo", Some("1.99.1".into()), None),
            rustup: ToolStatus::found("rustup", None, None),
            targets: vec![
                ToolStatus::found("x86_64-unknown-none", None, None),
                ToolStatus::missing("x86_64-unknown-uefi", "run `rustup target add x86_64-unknown-uefi`"),
            ],
            components: vec![ToolStatus::found("llvm-tools-preview", None, None)],
            tools: vec![],
            ok: false,
            problems: vec!["Rust target x86_64-unknown-uefi is not installed".into()],
        };
        assert_eq!(report.missing_targets(), vec!["x86_64-unknown-uefi"]);
        let cmds = install_commands(&report);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0][0], "rustup");
        assert!(cmds[0].contains(&"x86_64-unknown-uefi".to_string()));
    }

    #[test]
    fn install_commands_empty_when_nothing_missing() {
        let report = Report {
            rustc: ToolStatus::found("rustc", Some("1.99.1".into()), None),
            cargo: ToolStatus::found("cargo", Some("1.99.1".into()), None),
            rustup: ToolStatus::found("rustup", None, None),
            targets: vec![ToolStatus::found("x86_64-unknown-none", None, None)],
            components: vec![],
            tools: vec![],
            ok: true,
            problems: vec![],
        };
        assert!(install_commands(&report).is_empty());
        assert!(install_missing(&report, true).is_empty());
    }

    #[test]
    fn json_escaping() {
        assert_eq!(escape_json("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        assert_eq!(escape_json("plain"), "plain");
    }

    #[test]
    fn json_report_contains_expected_fields() {
        let report = Report {
            rustc: ToolStatus::found("rustc", Some("1.99.1".into()), None),
            cargo: ToolStatus::found("cargo", Some("1.99.1".into()), None),
            rustup: ToolStatus::found("rustup", None, None),
            targets: vec![],
            components: vec![],
            tools: vec![],
            ok: true,
            problems: vec![],
        };
        let json = to_json(&report);
        assert!(json.starts_with('{') && json.ends_with('}'));
        for field in ["\"ok\":true", "\"rustc\"", "\"cargo\"", "\"targets\"", "\"problems\""] {
            assert!(json.contains(field), "missing {field} in {json}");
        }
        // The JSON must be parseable by a real parser: check with a
        // structural property instead of pulling in serde.
        assert_eq!(json.matches('{').count(), json.matches('}').count());
    }

    #[test]
    fn plain_report_marks_missing_tools() {
        let report = Report {
            rustc: ToolStatus::found("rustc", Some("1.99.1".into()), None),
            cargo: ToolStatus::found("cargo", Some("1.99.1".into()), None),
            rustup: ToolStatus::found("rustup", None, None),
            targets: vec![ToolStatus::missing("x86_64-unknown-uefi", "run `rustup target add x86_64-unknown-uefi`")],
            components: vec![],
            tools: vec![],
            ok: false,
            problems: vec!["Rust target x86_64-unknown-uefi is not installed".into()],
        };
        let plain = to_plain(&report);
        assert!(plain.contains("MISSING"));
        assert!(plain.contains("x86_64-unknown-uefi"));
        assert!(plain.contains("rustos-toolchain install"));
    }

    #[test]
    fn which_finds_a_shell() {
        // `sh` exists on every Unix dev machine; this only pins down that
        // PATH searching works, not any RustOS-specific tool.
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-real-program-xyz").is_none());
    }
}
