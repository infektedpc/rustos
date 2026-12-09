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
//! `after` names services that should start first; it is recorded for
//! dependency ordering, which is a later piece — services currently
//! spawn in manifest order. `capabilities` are enforced by the
//! supervisor (spec Part 1 item 3): every `DeviceAccess` entry is
//! opened by PID 1 and passed down to the child at a fixed fd
//! number (see `supervisor::spawn` and the README); `Other` entries
//! are recorded only. A malformed capability entry fails the whole
//! manifest load.

use serde::Deserialize;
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
/// device and passes the fd down at spawn time. `Other` entries are
/// recorded only — they take no fd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capability {
    /// Access to a device node, e.g. `/dev/dri/card0`.
    DeviceAccess(String),
    /// Anything else, kept verbatim.
    Other(String),
}

impl Capability {
    /// Parse the spec's `DeviceAccess(/dev/...)` form, or a bare
    /// device path (which means the same thing). Anything else is
    /// kept verbatim as `Other` — except a malformed
    /// `DeviceAccess` form, which is an error: an empty string, a
    /// `DeviceAccess(` without its closing `)`, an empty path, or a
    /// relative path. A malformed entry fails the whole manifest
    /// load (the supervisor never starts with a capability it
    /// cannot honour), while an unknown-but-well-formed string stays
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
    /// Services that should start before this one (recorded, not
    /// enforced yet — see the module docs).
    #[serde(default)]
    pub after: Vec<String>,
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

/// A whole manifest file: a list of `[[service]]` tables.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub service: Vec<ServiceManifest>,
}

/// What can go wrong loading a manifest file.
#[derive(Debug)]
pub enum ManifestError {
    Io(std::io::Error),
    Parse(toml::de::Error),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::Io(e) => write!(f, "cannot read manifest: {e}"),
            ManifestError::Parse(e) => write!(f, "cannot parse manifest: {e}"),
        }
    }
}

impl std::error::Error for ManifestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ManifestError::Io(e) => Some(e),
            ManifestError::Parse(e) => Some(e),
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
    /// Parse a manifest from TOML text.
    pub fn from_toml(text: &str) -> Result<Manifest, toml::de::Error> {
        toml::from_str(text)
    }

    /// Load a manifest from a file.
    pub fn from_file(path: &str) -> Result<Manifest, ManifestError> {
        let text = std::fs::read_to_string(path)?;
        Ok(Self::from_toml(&text)?)
    }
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
    fn manifest_rejects_malformed_capability() {
        let err = Manifest::from_toml(
            "[[service]]\nname = \"x\"\nexec = \"/bin/true\"\ncapabilities = [\"DeviceAccess()\"]\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("DeviceAccess()"));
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
}
