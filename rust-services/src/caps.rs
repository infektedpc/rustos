//! Capabilities: what a connection is allowed to touch.
//!
//! A grant is a string in the config file:
//!
//! - `system:read` — `system.info`
//! - `files:read:<root>` — list/read/stat under `<root>`
//! - `files:write:<root>` — write under `<root>`
//! - `process:list` — `process.list`
//! - `process:run` — `process.run` / `process.input` / `process.resize` / `process.kill`
//! - `seat:read` — `seat.info`
//! - `shell:read` — shell state snapshot + diffs (host-enforced)
//! - `shell:act` — dispatch to any component (host-enforced)
//! - `shell:act:<component>` — dispatch to that component only
//! - `shell:window` — open/focus/minimize/close windows (host)
//! - `agent:task` — create/stop own tasks (host-enforced)
//! - `agent:approve` — approval authority: `identity.revoke`
//!   and `identity.list` here; approval cards host-side.
//!   Human only, in practice (AGENTIC.md §3.3).
//! - `audit:read` — `audit.list`, own entries only
//! - `audit:read:all` — `audit.list`, everyone's entries
//! - `net:connect:<host>` — future network service, per-host
//! - `session:handoff` — take/relinquish the session (host)
//!
//! One vocabulary across services and shell (AGENTIC.md
//! §3.3): every grant parses here even where enforcement is
//! host-side, so a badge reads the same everywhere and an
//! unknown grant is a startup error, never silently dropped.
//!
//! File grants are confined to their root: the canonical target
//! must sit under the canonical root, so `..` and symlink escapes
//! are rejected. A component only ever holds the grants its token
//! was given; there is no ambient authority.

use std::path::{Path, PathBuf};

/// One parsed grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    SystemRead,
    FilesRead(PathBuf),
    FilesWrite(PathBuf),
    ProcessList,
    ProcessRun,
    SeatRead,
    ShellRead,
    ShellAct,
    ShellActComponent(String),
    ShellWindow,
    AgentTask,
    AgentApprove,
    AuditRead,
    AuditReadAll,
    NetConnect(String),
    SessionHandoff,
}

impl Grant {
    /// Parse one grant string. Unknown grants are a config error,
    /// never silently dropped — a typo must not quietly widen or
    /// narrow access.
    pub fn parse(text: &str) -> Result<Grant, String> {
        match text {
            "system:read" => Ok(Grant::SystemRead),
            "process:list" => Ok(Grant::ProcessList),
            "process:run" => Ok(Grant::ProcessRun),
            "seat:read" => Ok(Grant::SeatRead),
            "shell:read" => Ok(Grant::ShellRead),
            "shell:act" => Ok(Grant::ShellAct),
            "shell:window" => Ok(Grant::ShellWindow),
            "agent:task" => Ok(Grant::AgentTask),
            "agent:approve" => Ok(Grant::AgentApprove),
            "audit:read" => Ok(Grant::AuditRead),
            "audit:read:all" => Ok(Grant::AuditReadAll),
            "session:handoff" => Ok(Grant::SessionHandoff),
            _ => {
                if let Some(root) = text.strip_prefix("files:read:") {
                    Ok(Grant::FilesRead(absolute_root(root, text)?))
                } else if let Some(root) = text.strip_prefix("files:write:") {
                    Ok(Grant::FilesWrite(absolute_root(root, text)?))
                } else if let Some(component) = text.strip_prefix("shell:act:") {
                    Ok(Grant::ShellActComponent(scoped_name(
                        component,
                        text,
                        "component",
                    )?))
                } else if let Some(host) = text.strip_prefix("net:connect:") {
                    Ok(Grant::NetConnect(scoped_name(host, text, "host")?))
                } else {
                    Err(format!("unknown grant: {text:?}"))
                }
            }
        }
    }

    /// Attenuation check (AGENTIC.md §3.4): is this grant
    /// covered by `requested` — i.e. may an approver grant
    /// `self` when `requested` is what was asked for? Equal
    /// grants cover; file roots cover roots beneath them
    /// (prefix-confined, component-wise); unscoped
    /// `shell:act` covers a component scope; `audit:read:all`
    /// covers `audit:read`; `net:connect:*` covers a host.
    /// Nothing else widens: `files:read` never covers
    /// `files:write`, and a narrower request never covers a
    /// broader approval.
    pub fn covered_by(&self, requested: &Grant) -> bool {
        match (self, requested) {
            (Grant::FilesRead(root), Grant::FilesRead(asked)) => root.starts_with(asked),
            (Grant::FilesWrite(root), Grant::FilesWrite(asked)) => root.starts_with(asked),
            (Grant::ShellActComponent(_), Grant::ShellAct) => true,
            (Grant::AuditRead, Grant::AuditReadAll) => true,
            (Grant::NetConnect(_), Grant::NetConnect(asked)) if asked == "*" => true,
            _ => self == requested,
        }
    }

    /// The canonical grant string (echoed back in the hello reply).
    pub fn as_str(&self) -> String {
        match self {
            Grant::SystemRead => "system:read".to_string(),
            Grant::FilesRead(root) => format!("files:read:{}", root.display()),
            Grant::FilesWrite(root) => format!("files:write:{}", root.display()),
            Grant::ProcessList => "process:list".to_string(),
            Grant::ProcessRun => "process:run".to_string(),
            Grant::SeatRead => "seat:read".to_string(),
            Grant::ShellRead => "shell:read".to_string(),
            Grant::ShellAct => "shell:act".to_string(),
            Grant::ShellActComponent(component) => format!("shell:act:{component}"),
            Grant::ShellWindow => "shell:window".to_string(),
            Grant::AgentTask => "agent:task".to_string(),
            Grant::AgentApprove => "agent:approve".to_string(),
            Grant::AuditRead => "audit:read".to_string(),
            Grant::AuditReadAll => "audit:read:all".to_string(),
            Grant::NetConnect(host) => format!("net:connect:{host}"),
            Grant::SessionHandoff => "session:handoff".to_string(),
        }
    }
}

/// The `<component>` in `shell:act:<component>` / `<host>` in
/// `net:connect:<host>`: non-empty, no whitespace or colons
/// (a colon would make the grant ambiguous). `*` is allowed
/// as a whole value for the dev token's grant-everything.
fn scoped_name(value: &str, whole: &str, what: &str) -> Result<String, String> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'*'))
    {
        return Err(format!("grant {whole:?}: {what} must be a plain name"));
    }
    Ok(value.to_string())
}

fn absolute_root(root: &str, whole: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(root);
    if root.is_empty() || !path.is_absolute() {
        return Err(format!(
            "grant {whole:?}: file root must be an absolute path"
        ));
    }
    Ok(path)
}

/// The grants one connection holds.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    grants: Vec<Grant>,
}

impl Capabilities {
    pub fn new(grants: Vec<Grant>) -> Self {
        Capabilities { grants }
    }

    /// Everything. Dev-token only — see the daemon's `--dev-token`.
    pub fn all() -> Self {
        Capabilities::new(vec![
            Grant::SystemRead,
            Grant::FilesRead(PathBuf::from("/")),
            Grant::FilesWrite(PathBuf::from("/")),
            Grant::ProcessList,
            Grant::ProcessRun,
            Grant::SeatRead,
            Grant::ShellRead,
            Grant::ShellAct,
            Grant::ShellWindow,
            Grant::AgentTask,
            Grant::AgentApprove,
            Grant::AuditRead,
            Grant::AuditReadAll,
            Grant::NetConnect("*".to_string()),
            Grant::SessionHandoff,
        ])
    }

    pub fn grant_strings(&self) -> Vec<String> {
        self.grants.iter().map(Grant::as_str).collect()
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    pub fn contains(&self, grant: &Grant) -> bool {
        self.grants.contains(grant)
    }

    /// Config grants plus live approved grants: the
    /// effective capability set a request is checked
    /// against, recomputed per request so an approval (or
    /// expiry, or revoke) takes effect on existing
    /// connections with no reconnect.
    pub fn extended(&self, extra: &[Grant]) -> Capabilities {
        let mut grants = self.grants.clone();
        grants.extend(extra.iter().cloned());
        Capabilities { grants }
    }

    pub fn system_read(&self) -> bool {
        self.grants.contains(&Grant::SystemRead)
    }

    pub fn process_list(&self) -> bool {
        self.grants.contains(&Grant::ProcessList)
    }

    pub fn process_run(&self) -> bool {
        self.grants.contains(&Grant::ProcessRun)
    }

    pub fn seat_read(&self) -> bool {
        self.grants.contains(&Grant::SeatRead)
    }

    pub fn shell_read(&self) -> bool {
        self.grants.contains(&Grant::ShellRead)
    }

    /// Unscoped `shell:act` covers every component;
    /// `shell:act:<component>` only that one. Enforcement is
    /// host-side; this is the shared vocabulary check.
    pub fn shell_act(&self, component: &str) -> bool {
        self.grants.iter().any(|grant| match grant {
            Grant::ShellAct => true,
            Grant::ShellActComponent(name) => name == component,
            _ => false,
        })
    }

    pub fn shell_window(&self) -> bool {
        self.grants.contains(&Grant::ShellWindow)
    }

    pub fn agent_task(&self) -> bool {
        self.grants.contains(&Grant::AgentTask)
    }

    pub fn agent_approve(&self) -> bool {
        self.grants.contains(&Grant::AgentApprove)
    }

    /// Own audit entries.
    pub fn audit_read(&self) -> bool {
        self.grants.contains(&Grant::AuditRead) || self.audit_read_all()
    }

    /// Everyone's audit entries.
    pub fn audit_read_all(&self) -> bool {
        self.grants.contains(&Grant::AuditReadAll)
    }

    pub fn net_connect(&self, host: &str) -> bool {
        self.grants.iter().any(|grant| match grant {
            Grant::NetConnect(allowed) => allowed == "*" || allowed == host,
            _ => false,
        })
    }

    pub fn session_handoff(&self) -> bool {
        self.grants.contains(&Grant::SessionHandoff)
    }

    /// Resolve `path` for reading: it must be absolute, exist, and
    /// its canonical form must sit under a `files:read` root.
    /// Returns the canonical path to actually open, so the check
    /// and the use cannot disagree about symlinks.
    pub fn confine_read(&self, path: &str) -> Result<PathBuf, ConfineError> {
        let target = absolute(path)?;
        let canonical = target
            .canonicalize()
            .map_err(|_| ConfineError::NotFound(path.to_string()))?;
        if self.under_any_root(&canonical, false) {
            Ok(canonical)
        } else {
            Err(ConfineError::Denied(path.to_string()))
        }
    }

    /// Resolve `path` for writing. The target may not exist yet:
    /// then its parent must exist, and the canonical parent plus
    /// the file name is what gets checked (and returned). An
    /// existing target is canonicalized itself, so writing through
    /// a symlink that points out of the root is rejected.
    pub fn confine_write(&self, path: &str) -> Result<PathBuf, ConfineError> {
        let target = absolute(path)?;
        let resolved = if target.exists() {
            target
                .canonicalize()
                .map_err(|_| ConfineError::NotFound(path.to_string()))?
        } else {
            let parent = target
                .parent()
                .ok_or_else(|| ConfineError::Invalid(path.to_string()))?;
            let name = target
                .file_name()
                .ok_or_else(|| ConfineError::Invalid(path.to_string()))?;
            let canonical_parent = parent
                .canonicalize()
                .map_err(|_| ConfineError::NotFound(path.to_string()))?;
            canonical_parent.join(name)
        };
        if self.under_any_root(&resolved, true) {
            Ok(resolved)
        } else {
            Err(ConfineError::Denied(path.to_string()))
        }
    }

    fn under_any_root(&self, canonical: &Path, write: bool) -> bool {
        self.grants.iter().any(|grant| {
            let root = match (grant, write) {
                (Grant::FilesRead(root), false) => root,
                (Grant::FilesWrite(root), true) => root,
                _ => return false,
            };
            // Canonicalize the root too: the root itself may be
            // reached through a symlink (e.g. /tmp on some systems).
            match root.canonicalize() {
                Ok(canonical_root) => canonical.starts_with(&canonical_root),
                Err(_) => false,
            }
        })
    }
}

fn absolute(path: &str) -> Result<PathBuf, ConfineError> {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(ConfineError::Invalid(path.display().to_string()))
    }
}

/// Why a file path was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfineError {
    /// Outside every granted root (or no matching grant at all).
    Denied(String),
    /// Does not exist (or its parent does not, for writes).
    NotFound(String),
    /// Not an absolute path, or no file name to write to.
    Invalid(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_grants() {
        assert_eq!(Grant::parse("system:read").unwrap(), Grant::SystemRead);
        assert_eq!(
            Grant::parse("files:read:/home/operator").unwrap(),
            Grant::FilesRead(PathBuf::from("/home/operator"))
        );
        assert_eq!(
            Grant::parse("files:write:/").unwrap(),
            Grant::FilesWrite(PathBuf::from("/"))
        );
        assert_eq!(Grant::parse("agent:approve").unwrap(), Grant::AgentApprove);
        assert_eq!(Grant::parse("audit:read").unwrap(), Grant::AuditRead);
        assert_eq!(Grant::parse("audit:read:all").unwrap(), Grant::AuditReadAll);
        assert_eq!(
            Grant::parse("shell:act:terminal").unwrap(),
            Grant::ShellActComponent("terminal".to_string())
        );
        assert_eq!(
            Grant::parse("net:connect:example.com").unwrap(),
            Grant::NetConnect("example.com".to_string())
        );
        assert!(Grant::parse("shell:act:").is_err());
        assert!(Grant::parse("net:connect:").is_err());
        assert!(Grant::parse("admin:revoke").is_err());
        assert!(Grant::parse("files:read:relative").is_err());
        assert!(Grant::parse("files:read:").is_err());
        assert!(Grant::parse("root:everything").is_err());
        assert!(Grant::parse("").is_err());
    }

    #[test]
    fn attenuation_coverage() {
        let parse = |s: &str| Grant::parse(s).unwrap();
        // Equal covers; different never does.
        assert!(parse("process:run").covered_by(&parse("process:run")));
        assert!(!parse("process:run").covered_by(&parse("process:list")));
        // File roots: beneath covers, above does not, and
        // prefix is component-wise (/tmp/ab is not under /tmp/a).
        assert!(parse("files:read:/tmp/a/sub").covered_by(&parse("files:read:/tmp/a")));
        assert!(parse("files:read:/tmp/a").covered_by(&parse("files:read:/tmp/a")));
        assert!(!parse("files:read:/tmp").covered_by(&parse("files:read:/tmp/a")));
        assert!(!parse("files:read:/tmp/ab").covered_by(&parse("files:read:/tmp/a")));
        // Read never covers write or vice versa.
        assert!(!parse("files:write:/tmp/a").covered_by(&parse("files:read:/tmp")));
        assert!(!parse("files:read:/tmp/a").covered_by(&parse("files:write:/tmp")));
        // Scoped variants narrow from their unscoped form.
        assert!(parse("shell:act:terminal").covered_by(&parse("shell:act")));
        assert!(!parse("shell:act").covered_by(&parse("shell:act:terminal")));
        assert!(parse("audit:read").covered_by(&parse("audit:read:all")));
        assert!(!parse("audit:read:all").covered_by(&parse("audit:read")));
        assert!(parse("net:connect:example.com").covered_by(&parse("net:connect:*")));
        assert!(!parse("net:connect:*").covered_by(&parse("net:connect:example.com")));
    }

    #[test]
    fn grant_strings_round_trip() {
        for text in [
            "system:read",
            "files:read:/home/operator",
            "files:write:/tmp",
            "process:list",
            "process:run",
            "seat:read",
            "shell:read",
            "shell:act",
            "shell:act:terminal",
            "shell:window",
            "agent:task",
            "agent:approve",
            "audit:read",
            "audit:read:all",
            "net:connect:example.com",
            "session:handoff",
        ] {
            assert_eq!(Grant::parse(text).unwrap().as_str(), text);
        }
    }
}
