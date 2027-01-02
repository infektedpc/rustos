//! Principals: who is on the other end of a connection.
//!
//! rustos is an agentic OS (see AGENTIC.md §3): a human
//! session, a shell component, an agent, and a task are all
//! principals in one registry, and all of them go through the
//! same dispatch and the same capability gate. There is no
//! back door for agents and no ambient authority for anyone —
//! a principal is a name, a kind, a set of grants, and
//! optionally an expiry. The token that proves the principal
//! is never echoed in any reply or audit entry.
//!
//! Principals come from the config file (see protocol.rs):
//! explicit `[[identities]]` entries, or legacy `[tokens]`
//! entries which become `component` principals with generated
//! names. Revocation is runtime state held by the server
//! (server.rs); this module is the config-side definition.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::caps::Capabilities;

/// The four principal kinds (AGENTIC.md §3.1). The kind
/// changes nothing about what the capability gate allows —
/// grants do that — it exists so the human can see *who* is
/// acting, in badges, `identity.list`, and the audit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityKind {
    Human,
    Component,
    Agent,
    Task,
}

impl IdentityKind {
    pub fn parse(text: &str) -> Result<IdentityKind, String> {
        match text {
            "human" => Ok(IdentityKind::Human),
            "component" => Ok(IdentityKind::Component),
            "agent" => Ok(IdentityKind::Agent),
            "task" => Ok(IdentityKind::Task),
            other => Err(format!(
                "unknown identity kind {other:?} \
                 (want human, component, agent, or task)"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            IdentityKind::Human => "human",
            IdentityKind::Component => "component",
            IdentityKind::Agent => "agent",
            IdentityKind::Task => "task",
        }
    }
}

/// How a principal proves itself at hello. `Sha256Hex` is
/// the preferred form (Stage A2): the config holds only the
/// SHA-256 of the token, so reading the config does not
/// hand out working credentials. `Plain` still parses for
/// bring-up and legacy `[tokens]`, with a startup warning.
/// Neither form is ever serialized into a reply, an audit
/// entry, or a log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenProof {
    Plain(String),
    Sha256Hex(String),
}

impl TokenProof {
    pub fn is_plaintext(&self) -> bool {
        matches!(self, TokenProof::Plain(_))
    }

    /// Constant-time match against a presented token.
    /// `presented_hash_hex` is the SHA-256 hex of the
    /// presented token, computed once per hello by the
    /// caller so every identity is compared the same way
    /// with no early exit across the registry.
    pub fn matches(&self, presented: &str, presented_hash_hex: &str) -> bool {
        match self {
            TokenProof::Plain(token) => {
                crate::protocol::constant_time_eq(token.as_bytes(), presented.as_bytes())
            }
            TokenProof::Sha256Hex(hash) => {
                crate::protocol::constant_time_eq(hash.as_bytes(), presented_hash_hex.as_bytes())
            }
        }
    }

    /// The hash this proof would match, for duplicate
    /// detection across mixed plain/hashed configs: a plain
    /// token and a hash of the same token are the same
    /// credential and must collide at startup.
    pub fn effective_hash_hex(&self) -> String {
        match self {
            TokenProof::Plain(token) => {
                crate::sha256::hex(&crate::sha256::sha256(token.as_bytes()))
            }
            TokenProof::Sha256Hex(hash) => hash.clone(),
        }
    }
}

/// One configured principal.
#[derive(Clone, Debug)]
pub struct Identity {
    pub proof: TokenProof,
    pub name: String,
    pub kind: IdentityKind,
    pub caps: Capabilities,
    /// Unix seconds after which the principal stops working.
    /// `None` never expires. Expiry is a scope limit, not a
    /// suggestion: an expired principal is denied visibly,
    /// with error code `expired`, at hello and mid-session
    /// alike (AGENTIC.md §3.6).
    pub expires_at: Option<i64>,
}

impl Identity {
    /// The canonical principal string (AGENTIC.md §3.1):
    /// `operator@seat0`, `component:terminal`, `agent:hello-nurse`,
    /// `task:keep-risky-green`. Task principals gain the `#n`
    /// instance suffix when task objects mint them at runtime
    /// (Stage A4); a config-defined task is the bare name
    /// until then.
    pub fn principal(&self) -> String {
        match self.kind {
            IdentityKind::Human => format!("{}@seat0", self.name),
            IdentityKind::Component => format!("component:{}", self.name),
            IdentityKind::Agent => format!("agent:{}", self.name),
            IdentityKind::Task => format!("task:{}", self.name),
        }
    }

    pub fn expired_at(&self, now_unix: i64) -> bool {
        self.expires_at.is_some_and(|expiry| now_unix >= expiry)
    }
}

/// Principal names appear in replies and audit entries, so
/// keep the name part boring: non-empty, `[A-Za-z0-9._-]`
/// only (the `@seat0` / `kind:` decoration is added by
/// [`Identity::principal`]). Anything else is a config error
/// at startup, not a surprise later.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("identity name must not be empty".to_string());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "identity name {name:?}: only letters, digits, '.', '_', '-' allowed"
        ));
    }
    Ok(())
}

/// Current time as Unix seconds (0 if the clock is before the
/// epoch, which only makes expiry checks conservative).
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// ISO 8601 timestamp with offset, e.g.
/// `2026-12-16T23:52:03+00:00`. Always UTC: the daemon has no
/// timezone database (and no dependency for one), and an
/// explicit `+00:00` offset is unambiguous everywhere — the
/// audit viewer renders local time. Hand-rolled civil-date
/// conversion, pinned by tests.
pub fn iso8601_utc(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let secs = unix_seconds.rem_euclid(86_400);
    let (hour, minute, second) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(name: &str, kind: IdentityKind) -> Identity {
        Identity {
            proof: TokenProof::Plain("t".to_string()),
            name: name.to_string(),
            kind,
            caps: Capabilities::default(),
            expires_at: None,
        }
    }

    #[test]
    fn token_proof_matching() {
        let hash = crate::sha256::hex(&crate::sha256::sha256(b"sekrit"));
        let hashed = TokenProof::Sha256Hex(hash.clone());
        assert!(hashed.matches("sekrit", &hash));
        let wrong = crate::sha256::hex(&crate::sha256::sha256(b"wrong"));
        assert!(!hashed.matches("wrong", &wrong));
        assert!(!hashed.is_plaintext());

        let plain = TokenProof::Plain("sekrit".to_string());
        assert!(plain.matches("sekrit", &hash));
        assert!(!plain.matches("wrong", &wrong));
        assert!(plain.is_plaintext());

        // Same credential, different storage: same effective
        // hash, so duplicate detection catches the pair.
        assert_eq!(plain.effective_hash_hex(), hashed.effective_hash_hex());
    }

    #[test]
    fn principal_strings() {
        assert_eq!(
            identity("operator", IdentityKind::Human).principal(),
            "operator@seat0"
        );
        assert_eq!(
            identity("terminal", IdentityKind::Component).principal(),
            "component:terminal"
        );
        assert_eq!(
            identity("hello-nurse", IdentityKind::Agent).principal(),
            "agent:hello-nurse"
        );
        assert_eq!(
            identity("keep-risky-green", IdentityKind::Task).principal(),
            "task:keep-risky-green"
        );
    }

    #[test]
    fn kind_parse_and_names() {
        assert_eq!(IdentityKind::parse("human").unwrap(), IdentityKind::Human);
        assert_eq!(IdentityKind::parse("agent").unwrap(), IdentityKind::Agent);
        assert_eq!(IdentityKind::parse("task").unwrap(), IdentityKind::Task);
        assert!(IdentityKind::parse("root").is_err());
        assert_eq!(IdentityKind::Agent.as_str(), "agent");
    }

    #[test]
    fn name_validation() {
        assert!(validate_name("operator").is_ok());
        assert!(validate_name("hello-nurse").is_ok());
        assert!(validate_name("shell.dock_2").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("has space").is_err());
        assert!(validate_name("agent:spoof").is_err());
        assert!(validate_name("operator@seat0").is_err());
    }

    #[test]
    fn expiry_boundary() {
        let mut id = identity("a", IdentityKind::Agent);
        id.expires_at = Some(1000);
        assert!(!id.expired_at(999));
        assert!(id.expired_at(1000));
        assert!(id.expired_at(1001));
    }

    #[test]
    fn iso8601_vectors() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(iso8601_utc(1_700_000_000), "2023-11-14T22:13:20+00:00");
        // Leap day.
        assert_eq!(iso8601_utc(1_709_164_800), "2024-02-29T00:00:00+00:00");
        // Year boundary.
        assert_eq!(iso8601_utc(1_767_225_599), "2025-12-31T23:59:59+00:00");
        assert_eq!(iso8601_utc(1_767_225_600), "2026-01-01T00:00:00+00:00");
    }
}
