//! TOML service manifests (spec Part 1: declarative manifests).
//!
//! A manifest is a list of `[[service]]` tables:
//!
//! ```toml
//! [[service]]
//! name = "compositor"
//! exec = "/bin/my-compositor"
//! args = []
//! after = ["seat-manager"]
//! restart = "OnFailure"
//! capabilities = ["DeviceAccess(/dev/dri/card0)"]
//! ```
//!
//! `restart` is one of `Always`, `OnFailure` (the default), `Never`.
//! `after` names services that must be *ready* before this one
//! spawns, and is enforced by the supervisor (dependency ordering,
//! spec Part 1 item 1 + Part 2 Stage 1 → Stage 2 → Stage 3): the
//! spawn order is resolved at load time (topological sort), and a
//! service is only released once every service in its `after` list
//! is ready. `ready_socket` declares how a service becomes ready:
//! when set, the service is ready once it is running *and* the
//! socket path exists (e.g. the seat daemon is ready once
//! `/run/seat.sock` exists). A service with no `ready_socket` is
//! ready as soon as it is running. `capabilities` are enforced by
//! the supervisor (spec Part 1 item 3): every `DeviceAccess` entry
//! is opened by PID 1 and passed down to the child at a fixed fd
//! number, and every `SeatAccess` entry is fulfilled by asking the
//! seat daemon for the named device's fd over its socket (see
//! `supervisor::spawn` and the README); `Other` entries are
//! recorded only. A malformed capability entry, an `after`
//! naming an unknown service, a dependency cycle, a duplicate
//! service name, or a relative `ready_socket` or `seat_socket`
//! path fails the whole manifest load, with the bad entry named.
//!
//! A manifest may also carry a top-level `seat_socket` field:
//!
//! ```toml
//! seat_socket = "/run/seat.sock"
//!
//! [[service]]
//! name = "compositor"
//! exec = "/bin/my-compositor"
//! capabilities = ["SeatAccess(gpu)", "SeatAccess(input0)"]
//! ```
//!
//! It names the seat daemon socket the supervisor asks for
//! `SeatAccess` fds (default `/run/seat.sock` when absent — the
//! `--seat-socket` flag on the `rust-init` binary overrides it).

use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;

/// Restart policy for a supervised service (spec Part 1 / §3a).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub enum RestartPolicy {
    Always,
    #[default]
    OnFailure,
    Never,
}

/// A capability a service declares it needs. `DeviceAccess` entries
/// are enforced by the supervisor (Part 1 item 3): PID 1 opens the
/// device and passes the fd down at spawn time. `SeatAccess` entries
/// are enforced the same way, but the fd comes from the seat daemon:
/// the supervisor asks it for the named device (`gpu`, `input0`,
/// ...) over the seat socket and passes the received fd down.
/// `Other` entries are recorded only — they take no fd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capability {
    /// Access to a device node, e.g. `/dev/dri/card0`.
    DeviceAccess(String),
    /// Access to a seat-served device, e.g. `gpu`, `input0` — the
    /// fd is requested from the seat daemon at spawn time.
    SeatAccess(String),
    /// Anything else, kept verbatim.
    Other(String),
}

impl Capability {
    /// Parse the spec's `DeviceAccess(/dev/...)` form, or a bare
    /// device path (which means the same thing), or the seat form
    /// `SeatAccess(gpu)` / `SeatAccess(input0)` — the fd for the
    /// named device is requested from the seat daemon at spawn
    /// time. Anything else is kept verbatim as `Other` — except a
    /// malformed `DeviceAccess` or `SeatAccess` form, which is an
    /// error: an empty string, a `DeviceAccess(` / `SeatAccess(`
    /// without its closing `)`, an empty path or name, a relative
    /// device path, or a seat device name containing whitespace. A
    /// malformed entry fails the whole manifest load (the
    /// supervisor never starts with a capability it cannot
    /// honour), while an unknown-but-well-formed string stays
    /// `Other` and is recorded only.
    pub fn parse(s: &str) -> Result<Capability, String> {
        let s = s.trim();
        if s.is_empty() {
            return Err("empty capability".to_string());
        }
        if let Some(rest) = s.strip_prefix("DeviceAccess") {
            let Some(inner) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
                return Err(format!(
                    "malformed capability {s:?}: expected DeviceAccess(/dev/...)"
                ));
            };
            let inner = inner.trim();
            if inner.is_empty() {
                return Err("malformed capability: DeviceAccess() has an empty path".to_string());
            }
            if !inner.starts_with('/') {
                return Err(format!(
                    "malformed capability {s:?}: device path must be absolute"
                ));
            }
            return Ok(Capability::DeviceAccess(inner.to_string()));
        }
        if let Some(rest) = s.strip_prefix("SeatAccess") {
            let Some(inner) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
                return Err(format!(
                    "malformed capability {s:?}: expected SeatAccess(gpu) or SeatAccess(input0)"
                ));
            };
            let inner = inner.trim();
            if inner.is_empty() {
                return Err(
                    "malformed capability: SeatAccess() has an empty device name".to_string(),
                );
            }
            if inner.chars().any(char::is_whitespace) {
                return Err(format!(
                    "malformed capability {s:?}: seat device name must not contain whitespace"
                ));
            }
            return Ok(Capability::SeatAccess(inner.to_string()));
        }
        if s.starts_with('/') {
            return Ok(Capability::DeviceAccess(s.to_string()));
        }
        Ok(Capability::Other(s.to_string()))
    }
}

impl<'de> Deserialize<'de> for Capability {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Capability::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// One service in a manifest.
#[derive(Clone, Debug, Deserialize)]
pub struct ServiceManifest {
    /// Service name (used in log lines).
    pub name: String,
    /// Binary to execute.
    pub exec: String,
    /// Arguments to the binary.
    #[serde(default)]
    pub args: Vec<String>,
    /// Services that must be ready before this one spawns
    /// (enforced — see the module docs). Resolved at manifest
    /// load: an unknown name or a cycle rejects the whole load.
    #[serde(default)]
    pub after: Vec<String>,
    /// Socket path whose existence marks this service ready, once
    /// it is running (e.g. `"/run/seat.sock"` for the seat daemon).
    /// `None` means ready as soon as it is running. Must be an
    /// absolute path when set — a relative path rejects the load.
    #[serde(default)]
    pub ready_socket: Option<String>,
    /// What to do when the service exits.
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Capabilities the service declares. `DeviceAccess` entries are
    /// enforced at spawn (the device is opened and its fd passed
    /// down); `Other` entries are recorded only. A malformed entry
    /// fails the manifest load.
    #[serde(default)]
    pub capabilities: Vec<Capability>,
}

/// A whole manifest file: a list of `[[service]]` tables, plus an
/// optional top-level `seat_socket` naming the seat daemon socket
/// the supervisor asks for `SeatAccess` fds
/// (`/run/seat.sock` when absent).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub seat_socket: Option<String>,
    #[serde(default)]
    pub service: Vec<ServiceManifest>,
}

/// What can go wrong loading a manifest file.
#[derive(Debug)]
pub enum ManifestError {
    Io(std::io::Error),
    Parse(toml::de::Error),
    /// The TOML parsed, but the dependency graph or a readiness
    /// declaration is bad (unknown dependency, cycle, duplicate
    /// name, relative `ready_socket` or `seat_socket`). The message
    /// names the bad entry.
    Validation(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::Io(e) => write!(f, "cannot read manifest: {e}"),
            ManifestError::Parse(e) => write!(f, "cannot parse manifest: {e}"),
            ManifestError::Validation(e) => write!(f, "invalid manifest: {e}"),
        }
    }
}

impl std::error::Error for ManifestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ManifestError::Io(e) => Some(e),
            ManifestError::Parse(e) => Some(e),
            ManifestError::Validation(_) => None,
        }
    }
}

impl From<std::io::Error> for ManifestError {
    fn from(e: std::io::Error) -> Self {
        ManifestError::Io(e)
    }
}

impl From<toml::de::Error> for ManifestError {
    fn from(e: toml::de::Error) -> Self {
        ManifestError::Parse(e)
    }
}

impl Manifest {
    /// Parse a manifest from TOML text. The TOML must parse *and*
    /// the dependency graph must validate — an unknown `after`
    /// name, a cycle, a duplicate service name, or a relative
    /// `ready_socket` rejects the whole load with the bad entry
    /// named (see [`ManifestError::Validation`]).
    pub fn from_toml(text: &str) -> Result<Manifest, ManifestError> {
        let manifest: Manifest = toml::from_str(text).map_err(ManifestError::Parse)?;
        manifest.validate().map_err(ManifestError::Validation)?;
        Ok(manifest)
    }

    /// Validate the dependency graph and the readiness
    /// declarations, without parsing. [`dependency_order`] does the
    /// graph work; this adds the `ready_socket` rule (absolute
    /// paths only — PID 1's working directory is `/`, so a relative
    /// path would be a silent footgun) and the same rule for the
    /// top-level `seat_socket`.
    fn validate(&self) -> Result<(), String> {
        let names: Vec<String> = self.service.iter().map(|s| s.name.clone()).collect();
        let deps: Vec<Vec<String>> = self.service.iter().map(|s| s.after.clone()).collect();
        dependency_order(&names, &deps)?;
        for svc in &self.service {
            if let Some(sock) = &svc.ready_socket {
                if !sock.starts_with('/') {
                    return Err(format!(
                        "service '{}': ready_socket {sock:?} must be an absolute path",
                        svc.name
                    ));
                }
            }
        }
        if let Some(sock) = &self.seat_socket {
            if !sock.starts_with('/') {
                return Err(format!("seat_socket {sock:?} must be an absolute path"));
            }
        }
        Ok(())
    }

    /// Load a manifest from a file.
    pub fn from_file(path: &str) -> Result<Manifest, ManifestError> {
        let text = std::fs::read_to_string(path)?;
        Self::from_toml(&text)
    }
}

/// Resolve a spawn order for services: dependencies before
/// dependents (topological sort, depth-first). `names[i]` is the
/// service at index `i`, `deps[i]` the services it lists in
/// `after`. Returns indices into the same order, dependencies
/// first — the order [`Supervisor::spawn_all`] uses.
///
/// Errors name the problem, never panic:
/// - a duplicate service name: `duplicate service name 'x'`;
/// - an `after` naming a service that does not exist:
///   `service 'a' depends on unknown service 'b'`;
/// - a dependency cycle, named in full:
///   `dependency cycle: a -> b -> a` (a self-dependency is a
///   cycle of length one).
pub fn dependency_order(names: &[String], deps: &[Vec<String>]) -> Result<Vec<usize>, String> {
    let mut index: HashMap<&str, usize> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        if index.insert(name.as_str(), i).is_some() {
            return Err(format!("duplicate service name '{name}'"));
        }
    }
    for (i, ds) in deps.iter().enumerate() {
        for d in ds {
            if !index.contains_key(d.as_str()) {
                return Err(format!(
                    "service '{}' depends on unknown service '{d}'",
                    names[i]
                ));
            }
        }
    }
    let mut mark: Vec<Option<Mark>> = vec![None; names.len()];
    let mut order: Vec<usize> = Vec::with_capacity(names.len());
    let mut stack: Vec<usize> = Vec::new();
    for i in 0..names.len() {
        visit(i, names, deps, &index, &mut mark, &mut stack, &mut order)?;
    }
    Ok(order)
}

/// DFS visit state for [`dependency_order`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Visiting,
    Done,
}

/// Depth-first visit for [`dependency_order`]: dependencies are
/// pushed before the service itself (post-order), so the returned
/// order has every dependency ahead of its dependents. `stack` is
/// the current DFS path — meeting a `Visiting` node on it is a
/// cycle, reported with the cycle's services in order.
#[allow(clippy::too_many_arguments)]
fn visit(
    idx: usize,
    names: &[String],
    deps: &[Vec<String>],
    index: &HashMap<&str, usize>,
    mark: &mut [Option<Mark>],
    stack: &mut Vec<usize>,
    order: &mut Vec<usize>,
) -> Result<(), String> {
    if mark[idx] == Some(Mark::Done) {
        return Ok(());
    }
    if mark[idx] == Some(Mark::Visiting) {
        let pos = stack.iter().position(|&i| i == idx).unwrap_or(0);
        let mut cycle: Vec<String> = stack[pos..].iter().map(|&i| names[i].clone()).collect();
        cycle.push(names[idx].clone());
        return Err(format!("dependency cycle: {}", cycle.join(" -> ")));
    }
    mark[idx] = Some(Mark::Visiting);
    stack.push(idx);
    for d in &deps[idx] {
        visit(index[d.as_str()], names, deps, index, mark, stack, order)?;
    }
    stack.pop();
    mark[idx] = Some(Mark::Done);
    order.push(idx);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_parse_accepts_spec_form_and_bare_path() {
        assert_eq!(
            Capability::parse("DeviceAccess(/dev/dri/card0)").unwrap(),
            Capability::DeviceAccess("/dev/dri/card0".to_string())
        );
        assert_eq!(
            Capability::parse("/dev/input").unwrap(),
            Capability::DeviceAccess("/dev/input".to_string())
        );
        assert_eq!(
            Capability::parse("something-else").unwrap(),
            Capability::Other("something-else".to_string())
        );
    }

    #[test]
    fn capability_parse_rejects_malformed_entries() {
        // Empty, empty DeviceAccess(), unbalanced parens, and a
        // relative path inside DeviceAccess(...) are all malformed —
        // and the error says what is wrong.
        for bad in [
            "",
            "   ",
            "DeviceAccess()",
            "DeviceAccess(   )",
            "DeviceAccess(/dev/dri/card0",
            "DeviceAccess/dev/dri/card0)",
            "DeviceAccess",
            "DeviceAccess(relative/path)",
        ] {
            let err = Capability::parse(bad).unwrap_err();
            assert!(!err.is_empty(), "empty error for {bad:?}");
        }
        // ...while a well-formed entry with surrounding whitespace
        // still parses.
        assert_eq!(
            Capability::parse("  DeviceAccess(/dev/dri/card0)  ").unwrap(),
            Capability::DeviceAccess("/dev/dri/card0".to_string())
        );
    }

    #[test]
    fn capability_parse_accepts_seat_access() {
        assert_eq!(
            Capability::parse("SeatAccess(gpu)").unwrap(),
            Capability::SeatAccess("gpu".to_string())
        );
        assert_eq!(
            Capability::parse("SeatAccess(input0)").unwrap(),
            Capability::SeatAccess("input0".to_string())
        );
        assert_eq!(
            Capability::parse("  SeatAccess(input1)  ").unwrap(),
            Capability::SeatAccess("input1".to_string())
        );
    }

    #[test]
    fn capability_parse_rejects_malformed_seat_access() {
        // Empty name, unbalanced parens, and a name with
        // whitespace are all malformed — and the error says what
        // is wrong.
        for bad in [
            "SeatAccess()",
            "SeatAccess(   )",
            "SeatAccess(gpu",
            "SeatAccess",
            "SeatAccess(gpu card)",
            "SeatAccess(gpu\tcard)",
        ] {
            let err = Capability::parse(bad).unwrap_err();
            assert!(!err.is_empty(), "empty error for {bad:?}");
        }
    }

    #[test]
    fn manifest_rejects_malformed_capability() {
        let err = Manifest::from_toml(
            "[[service]]\nname = \"x\"\nexec = \"/bin/true\"\ncapabilities = [\"DeviceAccess()\"]\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("DeviceAccess()"));
    }

    #[test]
    fn manifest_rejects_malformed_seat_capability() {
        let err = Manifest::from_toml(
            "[[service]]\nname = \"x\"\nexec = \"/bin/true\"\ncapabilities = [\"SeatAccess()\"]\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("SeatAccess()"));
    }

    #[test]
    fn manifest_parses_full_shape() {
        let text = r#"
            [[service]]
            name = "seat-manager"
            exec = "/bin/seatd"
            args = ["-g", "video"]
            restart = "Always"

            [[service]]
            name = "compositor"
            exec = "/bin/my-compositor"
            after = ["seat-manager"]
            restart = "OnFailure"
            capabilities = ["DeviceAccess(/dev/dri/card0)", "DeviceAccess(/dev/input)"]
        "#;
        let m = Manifest::from_toml(text).unwrap();
        assert_eq!(m.service.len(), 2);
        assert_eq!(m.service[0].name, "seat-manager");
        assert_eq!(
            m.service[0].args,
            vec!["-g".to_string(), "video".to_string()]
        );
        assert_eq!(m.service[0].restart, RestartPolicy::Always);
        assert_eq!(m.service[1].after, vec!["seat-manager".to_string()]);
        assert_eq!(
            m.service[1].capabilities,
            vec![
                Capability::DeviceAccess("/dev/dri/card0".to_string()),
                Capability::DeviceAccess("/dev/input".to_string()),
            ]
        );
    }

    #[test]
    fn manifest_defaults_are_sane() {
        let m = Manifest::from_toml("[[service]]\nname = \"x\"\nexec = \"/bin/true\"\n").unwrap();
        let svc = &m.service[0];
        assert!(svc.args.is_empty());
        assert!(svc.after.is_empty());
        assert_eq!(svc.restart, RestartPolicy::OnFailure);
        assert!(svc.capabilities.is_empty());
    }

    #[test]
    fn manifest_rejects_bad_restart_policy() {
        let err = Manifest::from_toml(
            "[[service]]\nname = \"x\"\nexec = \"/bin/true\"\nrestart = \"Sometimes\"\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("Sometimes"));
    }

    #[test]
    fn manifest_rejects_missing_exec() {
        assert!(Manifest::from_toml("[[service]]\nname = \"x\"\n").is_err());
    }

    #[test]
    fn manifest_from_missing_file_is_io_error() {
        let err = Manifest::from_file("/nonexistent/rust-init-services.toml").unwrap_err();
        assert!(matches!(err, ManifestError::Io(_)));
    }

    // -- Dependency ordering (spec Part 1 item 1) -----------------

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn deps(list: &[&[&str]]) -> Vec<Vec<String>> {
        list.iter()
            .map(|ds| ds.iter().map(|s| s.to_string()).collect())
            .collect()
    }

    #[test]
    fn dependency_order_puts_dependencies_first() {
        // Manifest order is deliberately backwards: the sort, not
        // the file, decides the spawn order.
        let order = dependency_order(
            &names(&["compositor", "seat-manager", "ipc-bus"]),
            &deps(&[&["seat-manager", "ipc-bus"], &[], &[]]),
        )
        .unwrap();
        // seat-manager and ipc-bus both before compositor.
        let pos = |i: usize| order.iter().position(|&x| x == i).unwrap();
        assert!(pos(1) < pos(0) && pos(2) < pos(0));
        // A chain resolves in chain order.
        let order =
            dependency_order(&names(&["c", "b", "a"]), &deps(&[&["b"], &["a"], &[]])).unwrap();
        assert_eq!(order, vec![2, 1, 0]);
    }

    #[test]
    fn dependency_order_rejects_unknown_dependency() {
        let err =
            dependency_order(&names(&["compositor"]), &deps(&[&["seat-manager"]])).unwrap_err();
        assert!(err.contains("compositor"), "got: {err}");
        assert!(err.contains("seat-manager"), "got: {err}");
        assert!(err.contains("unknown service"), "got: {err}");
    }

    #[test]
    fn dependency_order_rejects_cycles_by_name() {
        // Two-service cycle, named in full.
        let err = dependency_order(&names(&["a", "b"]), &deps(&[&["b"], &["a"]])).unwrap_err();
        assert!(err.contains("dependency cycle"), "got: {err}");
        assert!(err.contains('a') && err.contains('b'), "got: {err}");
        // A self-dependency is a cycle of length one.
        let err = dependency_order(&names(&["a"]), &deps(&[&["a"]])).unwrap_err();
        assert!(err.contains("dependency cycle: a -> a"), "got: {err}");
    }

    #[test]
    fn dependency_order_rejects_duplicate_names() {
        let err = dependency_order(&names(&["a", "a"]), &deps(&[&[], &[]])).unwrap_err();
        assert!(err.contains("duplicate service name 'a'"), "got: {err}");
    }

    #[test]
    fn manifest_rejects_unknown_dependency_and_cycle() {
        let err = Manifest::from_toml(
            "[[service]]\nname = \"compositor\"\nexec = \"/bin/true\"\nafter = [\"seat-manager\"]\n",
        )
        .unwrap_err();
        assert!(matches!(err, ManifestError::Validation(_)), "got: {err}");
        assert!(err.to_string().contains("seat-manager"), "got: {err}");

        let err = Manifest::from_toml(
            "[[service]]\nname = \"a\"\nexec = \"/bin/true\"\nafter = [\"b\"]\n\
             [[service]]\nname = \"b\"\nexec = \"/bin/true\"\nafter = [\"a\"]\n",
        )
        .unwrap_err();
        assert!(matches!(err, ManifestError::Validation(_)), "got: {err}");
        assert!(err.to_string().contains("dependency cycle"), "got: {err}");
    }

    #[test]
    fn manifest_rejects_relative_ready_socket() {
        let err = Manifest::from_toml(
            "[[service]]\nname = \"seat-manager\"\nexec = \"/bin/true\"\nready_socket = \"run/seat.sock\"\n",
        )
        .unwrap_err();
        assert!(matches!(err, ManifestError::Validation(_)), "got: {err}");
        assert!(err.to_string().contains("ready_socket"), "got: {err}");
    }

    #[test]
    fn manifest_accepts_ready_socket() {
        let m = Manifest::from_toml(
            "[[service]]\nname = \"seat-manager\"\nexec = \"/bin/true\"\nready_socket = \"/run/seat.sock\"\n\
             [[service]]\nname = \"compositor\"\nexec = \"/bin/true\"\nafter = [\"seat-manager\"]\n",
        )
        .unwrap();
        assert_eq!(m.service[0].ready_socket.as_deref(), Some("/run/seat.sock"));
        assert!(m.service[1].ready_socket.is_none());
    }

    #[test]
    fn manifest_accepts_seat_socket_and_seat_capabilities() {
        let m = Manifest::from_toml(
            "seat_socket = \"/tmp/seat.sock\"\n\
             [[service]]\nname = \"compositor\"\nexec = \"/bin/true\"\n\
             capabilities = [\"SeatAccess(gpu)\", \"SeatAccess(input0)\"]\n",
        )
        .unwrap();
        assert_eq!(m.seat_socket.as_deref(), Some("/tmp/seat.sock"));
        assert_eq!(
            m.service[0].capabilities,
            vec![
                Capability::SeatAccess("gpu".to_string()),
                Capability::SeatAccess("input0".to_string()),
            ]
        );
        // Absent, the seat socket is None — the supervisor falls
        // back to the default.
        let m = Manifest::from_toml("[[service]]\nname = \"x\"\nexec = \"/bin/true\"\n").unwrap();
        assert!(m.seat_socket.is_none());
    }

    #[test]
    fn manifest_rejects_relative_seat_socket() {
        let err = Manifest::from_toml(
            "seat_socket = \"run/seat.sock\"\n[[service]]\nname = \"x\"\nexec = \"/bin/true\"\n",
        )
        .unwrap_err();
        assert!(matches!(err, ManifestError::Validation(_)), "got: {err}");
        assert!(err.to_string().contains("seat_socket"), "got: {err}");
    }
}
