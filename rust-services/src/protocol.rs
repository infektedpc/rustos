//! The wire protocol: newline-delimited JSON, version 1.
//!
//! One JSON object per line. Every message carries `"v":1`; a
//! message with another version gets a clean `version` error —
//! never a crash, never a guess (the house rule from
//! `rust-init/src/protocol.rs`). Lines are capped at
//! [`MAX_LINE_BYTES`]; an oversize line closes that connection
//! and the daemon keeps serving the others.
//!
//! Shapes (see the crate README for the full spec):
//!
//! - hello:   `{"v":1,"type":"hello","token":"..."}`
//! - request: `{"v":1,"id":N,"type":"request","method":"files.list","params":{...}}`
//! - reply:   `{"v":1,"id":N,"type":"reply","ok":true,"result":{...}}`
//! - error:   `{"v":1,"id":N,"type":"reply","ok":false,"error":{"code":"denied","message":"..."}}`
//! - event:   `{"v":1,"type":"event","event":"process.output","data":{...}}`

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::caps::{Capabilities, Grant};
use crate::identity::{validate_name, Identity, IdentityKind, TokenProof};

/// Protocol version. Every message carries it.
pub const PROTOCOL_VERSION: u64 = 1;

/// Hard cap on one NDJSON line (1 MiB). File reads are capped well
/// below this by default; anything bigger is garbage or hostile.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// A service-level error: a stable machine-readable `code` plus a
/// human-readable `message`.
#[derive(Clone, Debug)]
pub struct SvcError {
    pub code: &'static str,
    pub message: String,
}

impl SvcError {
    pub fn denied(message: impl Into<String>) -> Self {
        SvcError {
            code: "denied",
            message: message.into(),
        }
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        SvcError {
            code: "not_found",
            message: message.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        SvcError {
            code: "invalid",
            message: message.into(),
        }
    }
    pub fn too_large(message: impl Into<String>) -> Self {
        SvcError {
            code: "too_large",
            message: message.into(),
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        SvcError {
            code: "internal",
            message: message.into(),
        }
    }
    pub fn version(message: impl Into<String>) -> Self {
        SvcError {
            code: "version",
            message: message.into(),
        }
    }
    /// The identity's scope has run out (`expires_at` passed).
    /// Visible denial: the connection stays up so the agent
    /// sees *why* it stopped working instead of guessing.
    pub fn expired(message: impl Into<String>) -> Self {
        SvcError {
            code: "expired",
            message: message.into(),
        }
    }
    /// The identity was revoked by an `agent:approve` holder.
    /// Same visibility rule as `expired`.
    pub fn revoked(message: impl Into<String>) -> Self {
        SvcError {
            code: "revoked",
            message: message.into(),
        }
    }
    /// Re-asking too soon: an identical grant request was
    /// denied recently (AGENTIC.md §3.5 — denial is final
    /// for that request, re-asking is rate-limited, never a
    /// retry loop).
    pub fn rate_limited(message: impl Into<String>) -> Self {
        SvcError {
            code: "rate_limited",
            message: message.into(),
        }
    }
}

impl From<crate::caps::ConfineError> for SvcError {
    fn from(err: crate::caps::ConfineError) -> Self {
        use crate::caps::ConfineError;
        match err {
            ConfineError::Denied(path) => {
                SvcError::denied(format!("{path} is outside the granted file roots"))
            }
            ConfineError::NotFound(path) => SvcError::not_found(format!("{path} not found")),
            ConfineError::Invalid(path) => {
                SvcError::invalid(format!("{path} is not an absolute path"))
            }
        }
    }
}

/// Build a success reply echoing the request id.
pub fn reply_ok(id: &Value, result: Value) -> Value {
    json!({"v": PROTOCOL_VERSION, "id": id, "type": "reply", "ok": true, "result": result})
}

/// Build an error reply echoing the request id.
pub fn reply_err(id: &Value, err: &SvcError) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "id": id,
        "type": "reply",
        "ok": false,
        "error": {"code": err.code, "message": err.message},
    })
}

/// Build an unsolicited event message.
pub fn event(name: &str, data: Value) -> Value {
    json!({"v": PROTOCOL_VERSION, "type": "event", "event": name, "data": data})
}

/// Check a parsed message's version field. Missing or non-1 is a
/// `version` error.
pub fn check_version(msg: &Value) -> Result<(), SvcError> {
    match msg.get("v").and_then(Value::as_u64) {
        Some(PROTOCOL_VERSION) => Ok(()),
        Some(other) => Err(SvcError::version(format!(
            "protocol version {other} not supported (this daemon speaks {PROTOCOL_VERSION})"
        ))),
        None => Err(SvcError::version(
            "message has no \"v\" version field".to_string(),
        )),
    }
}

/// Identity config, from the config TOML. Two shapes, one
/// meaning:
///
/// ```toml
/// # Explicit identities (preferred): name, kind, scope.
/// # token_sha256 is the preferred credential form: the
/// # config holds only the hash (`rust-services hash-token`
/// # mints one from stdin). Plain `token` still parses,
/// # with a startup warning.
/// [[identities]]
/// name = "operator"
/// kind = "human"            # human | agent | component
/// token_sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
/// grants = ["agent:approve", "audit:read:all", "system:read"]
///
/// [[identities]]
/// name = "agent-1"
/// kind = "agent"
/// token = "another-long-random-token"
/// grants = ["files:read:/home/operator", "process:run"]
/// expires_at = 1799999999   # optional, Unix seconds
///
/// # Legacy token -> grants. Still parses: each entry becomes
/// # a `component` principal (component:legacy-1, ...) in
/// # sorted-token order, with no expiry. Prefer
/// # [[identities]] for stable names the human recognises.
/// [tokens]
/// "some-long-random-token" = ["system:read"]
/// ```
#[derive(Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub tokens: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub identities: Vec<ConfigIdentity>,
}

#[derive(Debug, Deserialize)]
pub struct ConfigIdentity {
    pub name: String,
    pub kind: String,
    /// Plaintext token. Exactly one of `token` /
    /// `token_sha256` must be set.
    #[serde(default)]
    pub token: Option<String>,
    /// SHA-256 of the token, hex (64 chars, either case).
    #[serde(default)]
    pub token_sha256: Option<String>,
    #[serde(default)]
    pub grants: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

impl Config {
    /// Parse and validate a config into identities. Bad grant
    /// strings, unknown kinds, duplicate names, and duplicate
    /// tokens all fail here, at startup, not at first
    /// connection.
    pub fn from_toml(text: &str) -> Result<ParsedConfig, String> {
        let config: Config =
            toml::from_str(text).map_err(|e| format!("cannot parse config: {e}"))?;
        let mut identities: Vec<Identity> = Vec::new();
        for entry in config.identities {
            validate_name(&entry.name)?;
            let proof = match (entry.token, entry.token_sha256) {
                (Some(token), None) => {
                    if token.is_empty() {
                        return Err(format!("identity {:?} has an empty token", entry.name));
                    }
                    TokenProof::Plain(token)
                }
                (None, Some(hash)) => {
                    TokenProof::Sha256Hex(validate_sha256_hex(&hash, &entry.name)?)
                }
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "identity {:?} sets both token and token_sha256; pick one",
                        entry.name
                    ));
                }
                (None, None) => {
                    return Err(format!(
                        "identity {:?} sets neither token nor token_sha256",
                        entry.name
                    ));
                }
            };
            identities.push(Identity {
                proof,
                name: entry.name,
                kind: IdentityKind::parse(&entry.kind)?,
                caps: Capabilities::new(parse_grants(&entry.grants)?),
                expires_at: entry.expires_at,
            });
        }
        // Legacy [tokens]: deterministic generated names, so
        // identity.list and the audit log have something stable
        // to show. Sorted by token because TOML table order is
        // not preserved through a HashMap.
        let mut legacy: Vec<(String, Vec<String>)> = config.tokens.into_iter().collect();
        legacy.sort_by(|a, b| a.0.cmp(&b.0));
        for (index, (token, grants)) in legacy.into_iter().enumerate() {
            if token.is_empty() {
                return Err("config has an empty token".to_string());
            }
            identities.push(Identity {
                proof: TokenProof::Plain(token),
                name: format!("legacy-{}", index + 1),
                kind: IdentityKind::Component,
                caps: Capabilities::new(parse_grants(&grants)?),
                expires_at: None,
            });
        }
        for (i, a) in identities.iter().enumerate() {
            for b in &identities[i + 1..] {
                if a.name == b.name {
                    return Err(format!("duplicate identity name {:?}", a.name));
                }
                // Compare effective hashes so a plain token
                // and a hash of the same token still collide.
                if a.proof.effective_hash_hex() == b.proof.effective_hash_hex() {
                    return Err(format!(
                        "identities {:?} and {:?} share a token",
                        a.name, b.name
                    ));
                }
            }
        }
        Ok(ParsedConfig { identities })
    }
}

/// A `token_sha256` config value: exactly 64 hex chars,
/// normalized to lowercase (the form hello compares).
fn validate_sha256_hex(hash: &str, name: &str) -> Result<String, String> {
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(hash.to_ascii_lowercase())
    } else {
        Err(format!(
            "identity {name:?}: token_sha256 must be 64 hex characters \
             (mint one with `rust-services hash-token`)"
        ))
    }
}

fn parse_grants(grants: &[String]) -> Result<Vec<Grant>, String> {
    grants.iter().map(|grant| Grant::parse(grant)).collect()
}

/// A validated config: the identities allowed to connect.
/// Runtime state (revoked, live connections) is the server's,
/// built from these definitions at startup.
#[derive(Debug, Default)]
pub struct ParsedConfig {
    pub identities: Vec<Identity>,
}

impl ParsedConfig {
    pub fn is_empty(&self) -> bool {
        self.identities.is_empty()
    }

    /// Principals still holding plaintext tokens, for the
    /// startup warning. Names only, never the tokens.
    pub fn plaintext_principals(&self) -> Vec<String> {
        self.identities
            .iter()
            .filter(|identity| identity.proof.is_plaintext())
            .map(|identity| identity.principal())
            .collect()
    }
}

/// Byte equality without early exit on a difference. Length
/// difference still leaks through timing, which is accepted for
/// slice 1 (tokens are long random strings; see README).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: u8 = (a.len() != b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_check() {
        assert!(check_version(&json!({"v": 1})).is_ok());
        assert_eq!(check_version(&json!({"v": 2})).unwrap_err().code, "version");
        assert_eq!(check_version(&json!({})).unwrap_err().code, "version");
        assert_eq!(
            check_version(&json!({"v": "1"})).unwrap_err().code,
            "version"
        );
    }

    #[test]
    fn legacy_tokens_become_component_identities() {
        let config =
            Config::from_toml("[tokens]\n\"sekrit\" = [\"system:read\", \"files:read:/tmp\"]\n")
                .unwrap();
        assert_eq!(config.identities.len(), 1);
        let identity = &config.identities[0];
        assert_eq!(identity.proof, TokenProof::Plain("sekrit".to_string()));
        assert_eq!(identity.name, "legacy-1");
        assert_eq!(identity.principal(), "component:legacy-1");
        assert_eq!(identity.kind, IdentityKind::Component);
        assert_eq!(identity.expires_at, None);
        assert!(identity.caps.system_read());
        assert!(!identity.caps.process_run());
    }

    #[test]
    fn explicit_identities_parse() {
        let config = Config::from_toml(
            "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
             token = \"tok-operator\"\ngrants = [\"agent:approve\", \"audit:read:all\"]\n\
             [[identities]]\nname = \"agent-1\"\nkind = \"agent\"\n\
             token = \"tok-agent\"\ngrants = [\"process:run\"]\n\
             expires_at = 1799999999\n",
        )
        .unwrap();
        assert_eq!(config.identities.len(), 2);
        let operator = &config.identities[0];
        assert_eq!(operator.kind, IdentityKind::Human);
        assert!(operator.caps.agent_approve());
        assert!(operator.caps.audit_read_all());
        let agent = &config.identities[1];
        assert_eq!(agent.kind, IdentityKind::Agent);
        assert_eq!(agent.expires_at, Some(1799999999));
    }

    #[test]
    fn config_rejects_bad_identities() {
        // Duplicate name.
        assert!(Config::from_toml(
            "[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken=\"t1\"\n\
             [[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken=\"t2\"\n"
        )
        .is_err());
        // Duplicate token.
        assert!(Config::from_toml(
            "[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken=\"t\"\n\
             [[identities]]\nname=\"b\"\nkind=\"agent\"\ntoken=\"t\"\n"
        )
        .is_err());
        // Unknown kind, bad name, empty token.
        assert!(
            Config::from_toml("[[identities]]\nname=\"a\"\nkind=\"root\"\ntoken=\"t\"\n").is_err()
        );
        assert!(Config::from_toml(
            "[[identities]]\nname=\"has space\"\nkind=\"agent\"\ntoken=\"t\"\n"
        )
        .is_err());
        assert!(
            Config::from_toml("[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken=\"\"\n").is_err()
        );
    }

    #[test]
    fn hashed_token_identities_parse() {
        // sha256("sekrit"), uppercase in config to prove
        // normalization.
        let hash = crate::sha256::hex(&crate::sha256::sha256(b"sekrit"));
        let config = Config::from_toml(&format!(
            "[[identities]]\nname = \"operator\"\nkind = \"human\"\n\
             token_sha256 = \"{}\"\ngrants = [\"agent:approve\"]\n",
            hash.to_ascii_uppercase()
        ))
        .unwrap();
        let operator = &config.identities[0];
        assert_eq!(operator.proof, TokenProof::Sha256Hex(hash.clone()));
        assert!(operator.proof.matches("sekrit", &hash));
        assert!(config.plaintext_principals().is_empty());

        // Plaintext principals are named for the warning.
        let config =
            Config::from_toml("[[identities]]\nname = \"a\"\nkind = \"agent\"\ntoken = \"t\"\n")
                .unwrap();
        assert_eq!(config.plaintext_principals(), vec!["agent:a".to_string()]);

        // Both, neither, and malformed hashes are startup
        // errors.
        assert!(Config::from_toml(&format!(
            "[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken=\"t\"\ntoken_sha256=\"{hash}\"\n"
        ))
        .is_err());
        assert!(Config::from_toml("[[identities]]\nname=\"a\"\nkind=\"agent\"\n").is_err());
        assert!(Config::from_toml(
            "[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken_sha256=\"xyz\"\n"
        )
        .is_err());
        assert!(Config::from_toml(&format!(
            "[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken_sha256=\"{}\"\n",
            "g".repeat(64)
        ))
        .is_err());

        // A plain token and a hash of the same token are
        // the same credential: duplicate.
        assert!(Config::from_toml(&format!(
            "[[identities]]\nname=\"a\"\nkind=\"agent\"\ntoken=\"sekrit\"\n\
             [[identities]]\nname=\"b\"\nkind=\"agent\"\ntoken_sha256=\"{hash}\"\n"
        ))
        .is_err());
    }

    #[test]
    fn config_rejects_bad_grants() {
        assert!(Config::from_toml("[tokens]\n\"t\" = [\"everything\"]\n").is_err());
        assert!(Config::from_toml("not toml at all =[").is_err());
    }

    #[test]
    fn constant_time_eq_basics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }
}
